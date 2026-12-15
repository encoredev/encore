use std::sync::Arc;
use std::time::Instant;

use encore_clickhouse::{Client, Column, Credentials, Error, Request, Summary, Value};
use futures_util::FutureExt as _;
use opentelemetry::metrics::{Histogram, MeterProvider as _};
use opentelemetry::trace::{Span as _, SpanKind, Status, TraceContextExt as _, Tracer as _};
use opentelemetry::{Context, KeyValue};

use crate::names::EncoreName;
use crate::resource_lifecycle::Lifecycle;
use crate::telemetry::metrics::DURATION_BOUNDARIES;
use crate::telemetry::semconv::{attr, metric, value};
use crate::telemetry::{self, Span, Tracer};

/// What a handle to a database may do: which of the database's users its
/// requests are made as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Access {
    /// Reads: `SELECT`, `SHOW`.
    Read,
    /// Reads, and changes to rows: `INSERT`, `ALTER … UPDATE/DELETE`.
    Write,
    /// Anything on the database, its schema included.
    Admin,
}

impl Access {
    fn index(self) -> usize {
        match self {
            Access::Read => 0,
            Access::Write => 1,
            Access::Admin => 2,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Access::Read => "read",
            Access::Write => "write",
            Access::Admin => "admin",
        }
    }
}

/// A query: its SQL, the values of its `{name:Type}` parameters, and the
/// settings it runs with.
#[derive(Clone, Debug, Default)]
pub struct Query {
    pub sql: String,
    pub params: Vec<(String, Value)>,
    pub settings: Vec<(String, String)>,
    pub query_id: Option<String>,
}

impl Query {
    pub fn new(sql: impl Into<String>) -> Self {
        Query {
            sql: sql.into(),
            ..Default::default()
        }
    }

    pub fn param(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.params.push((name.into(), value.into()));
        self
    }

    pub fn setting(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.settings.push((name.into(), value.into()));
        self
    }

    pub fn query_id(mut self, id: impl Into<String>) -> Self {
        self.query_id = Some(id.into());
        self
    }
}

/// Inserted rows: each row's value of each column, `None` where the row
/// leaves the column out (see [`Insert::rows`]).
pub type InsertRows = Vec<Vec<Option<Value>>>;

/// Rows to insert into a table.
#[derive(Clone, Debug, Default)]
pub struct Insert {
    /// `table`, or `db.table`.
    pub table: String,
    pub columns: Vec<String>,
    /// Each row's values for `columns`, in order. `None` leaves the column
    /// out of that row: it gets the column's default. `Some(Value::Null)`
    /// is NULL, which a column that isn't `Nullable` also takes as its
    /// default.
    pub rows: InsertRows,
    pub settings: Vec<(String, String)>,
    pub query_id: Option<String>,
}

impl Insert {
    /// Rows as maps of column to value: the columns are the union of the
    /// rows' keys, in the order they're first seen, and a key a row lacks
    /// gets the column's default.
    pub fn from_maps<K: Into<String>>(
        table: impl Into<String>,
        rows: impl IntoIterator<Item = Vec<(K, Value)>>,
    ) -> Self {
        let mut columns: Vec<String> = Vec::new();
        let mut index = std::collections::HashMap::new();
        let mut keyed = Vec::new();
        for row in rows {
            let mut cells = Vec::new();
            for (k, v) in row {
                let k: String = k.into();
                let i = *index.entry(k.clone()).or_insert_with(|| {
                    columns.push(k);
                    columns.len() - 1
                });
                cells.push((i, v));
            }
            keyed.push(cells);
        }
        let rows = keyed
            .into_iter()
            .map(|cells| {
                let mut row = vec![None; columns.len()];
                for (i, v) in cells {
                    row[i] = Some(v);
                }
                row
            })
            .collect();
        Insert {
            table: table.into(),
            columns,
            rows,
            ..Default::default()
        }
    }
}

/// What a database's calls are recorded with.
#[derive(Clone)]
pub(crate) struct Instruments {
    tracer: Tracer,
    durations: Option<Histogram<f64>>,
}

impl Instruments {
    pub(crate) fn new(
        telemetry: &telemetry::Pipeline,
        meters: Option<&telemetry::MeterProvider>,
    ) -> Self {
        let tracer = telemetry.tracer();
        let durations = meters.map(|meters| {
            meters
                .meter_with_scope(tracer.scope().clone())
                .f64_histogram(metric::DB_CLIENT_OPERATION_DURATION)
                .with_unit("s")
                .with_description("Duration of database client operations.")
                .with_boundaries(DURATION_BOUNDARIES.to_vec())
                .build()
        });
        Instruments { tracer, durations }
    }
}

/// How a configured database is reached.
pub(crate) struct Reach {
    pub client: Client,
    /// The database's name on the server.
    pub cloud_name: String,
    /// The user of each access level that has one: read, write, admin.
    pub users: [Option<Credentials>; 3],
    /// The role requests act as: the hosted service's, for attribution.
    pub role: Option<String>,
    pub host: String,
    pub port: u16,
}

/// A ClickHouse database. Cheap to share: SDK handles hold an `Arc`.
pub struct Database {
    name: EncoreName,
    reach: Result<Reach, String>,
    instruments: Instruments,
    lifecycle: Lifecycle,
}

impl Database {
    pub(crate) fn new(
        name: EncoreName,
        reach: Reach,
        instruments: Instruments,
        lifecycle: Lifecycle,
    ) -> Self {
        Database {
            name,
            reach: Ok(reach),
            instruments,
            lifecycle,
        }
    }

    /// A database every call of which fails with `reason`.
    pub(crate) fn unavailable(
        name: EncoreName,
        reason: String,
        instruments: Instruments,
        lifecycle: Lifecycle,
    ) -> Self {
        Database {
            name,
            reach: Err(reason),
            instruments,
            lifecycle,
        }
    }

    /// The name the app declares the database by.
    pub fn name(&self) -> &EncoreName {
        &self.name
    }

    /// The database's name on the server.
    pub fn cloud_name(&self) -> Result<&str, Error> {
        Ok(&self.reach()?.cloud_name)
    }

    fn reach(&self) -> Result<&Reach, Error> {
        if self.lifecycle.is_closed() {
            return Err(Error::Unavailable("the runtime is shut down".into()));
        }
        self.reach
            .as_ref()
            .map_err(|r| Error::Unavailable(r.clone()))
    }

    /// The user requests of `access` are made as: its own, or the next
    /// level up's.
    fn user(&self, access: Access) -> Result<&Credentials, Error> {
        let reach = self.reach()?;
        reach
            .users
            .iter()
            .skip(access.index())
            .flatten()
            .next()
            .ok_or_else(|| {
                Error::Unavailable(format!(
                    "the runtime config has no user for {} access to ClickHouse database {}: \
                     Encore gives a service the access its code was found to use",
                    access.word(),
                    self.name
                ))
            })
    }

    /// A URL to connect to the database with as `access`'s user, for a
    /// ClickHouse client of the app's own: `http[s]://user:password@host:port/database`.
    ///
    /// It carries the user's grants and nothing else: the `readonly = 2` and
    /// the service role this handle's own calls are made with are not in it.
    /// Where the database has no user of `access`'s own, that is the next
    /// level up's, which the process holds in its runtime config either way;
    /// a deployment that needs reads kept from writing gives the database a
    /// read user.
    pub fn connection_string(&self, access: Access) -> Result<String, Error> {
        let reach = self.reach()?;
        let user = self.user(access)?;
        let mut url = reach.client.url().clone();
        url.set_username(&user.user)
            .and_then(|_| url.set_password(Some(&user.password)))
            .map_err(|_| Error::InvalidArgument("the server URL can't carry a user".into()))?;
        url.set_path(&format!("/{}", reach.cloud_name));
        url.set_query(None);
        Ok(url.to_string())
    }

    fn request(&self, access: Access, q: Query) -> Result<Request, Error> {
        let reach = self.reach()?;
        let user = self.user(access)?;
        let mut r = Request::new(q.sql).database(&reach.cloud_name);
        r.credentials = Some(user.clone());
        r.query_id = q.query_id;
        for (name, v) in &q.params {
            r.params.push((name.clone(), v.to_param_text()));
        }
        // The caller's settings, but those the access control sets itself:
        // the server takes a URL parameter given twice as its last value, so
        // a caller's `readonly = 0` or `role` would otherwise undo them.
        let mut enforced: Vec<(String, String)> = Vec::new();
        if let Some(role) = &reach.role {
            // The HTTP interface's `SET ROLE` for one request.
            enforced.push(("role".into(), role.clone()));
        }
        if access == Access::Read {
            // Keeps a higher level's user, which reads fall back to, from
            // writing. On the read user's own requests too: ClickHouse only
            // stops a query whose client went away
            // (`cancel_http_readonly_queries_on_client_close`) if the
            // request is read-only by setting, whatever the user's grants.
            enforced.push(("readonly".into(), "2".into()));
        }
        r.settings = q
            .settings
            .into_iter()
            .filter(|(name, _)| !enforced.iter().any(|(e, _)| e == name))
            .collect();
        r.settings.extend(enforced);
        Ok(r)
    }

    /// Runs a query and streams its rows, in the current trace context.
    pub async fn query(&self, access: Access, q: Query) -> Result<Rows, Error> {
        self.query_in(access, q, &Context::current()).await
    }

    /// [`Self::query`], its span a child of `parent`.
    pub async fn query_in(
        &self,
        access: Access,
        q: Query,
        parent: &Context,
    ) -> Result<Rows, Error> {
        let mut span = self.start(&q.sql, parent);
        let result = async {
            let mut req = self.request(access, q)?;
            if access == Access::Read {
                // Closing the response stops the query.
                req.settings.push((
                    "cancel_http_readonly_queries_on_client_close".into(),
                    "1".into(),
                ));
            }
            let client = self.reach()?.client.clone();
            self.lifecycle
                .run(async move { client.query(req).await })
                .await
                .map_err(|_| Error::Unavailable("the runtime is shut down".into()))?
        }
        .await;
        match result {
            Ok(rows) => {
                span.query_id(&rows.summary().query_id);
                Ok(Rows {
                    inner: rows,
                    span: Some(span),
                    rows: 0,
                    token: self.lifecycle.token(),
                })
            }
            Err(e) => {
                span.end(Err(&e), 0);
                Err(e)
            }
        }
    }

    /// Runs a statement, discarding any rows, in the current trace context.
    pub async fn exec(&self, access: Access, q: Query) -> Result<Summary, Error> {
        self.exec_in(access, q, &Context::current()).await
    }

    /// [`Self::exec`], its span a child of `parent`.
    pub async fn exec_in(
        &self,
        access: Access,
        q: Query,
        parent: &Context,
    ) -> Result<Summary, Error> {
        let mut span = self.start(&q.sql, parent);
        let result = async {
            let mut req = self.request(access, q)?;
            if access == Access::Read {
                // As for a query: dropping the call stops it.
                req.settings.push((
                    "cancel_http_readonly_queries_on_client_close".into(),
                    "1".into(),
                ));
            }
            let client = self.reach()?.client.clone();
            self.lifecycle
                .run(async move { client.exec(req).await })
                .await
                .map_err(|_| Error::Unavailable("the runtime is shut down".into()))?
        }
        .await;
        match &result {
            Ok(s) => {
                span.query_id(&s.query_id);
                span.end(Ok(()), s.written_rows);
            }
            Err(e) => span.end(Err(e), 0),
        }
        result
    }

    /// Inserts rows (see [`Insert`]), in the current trace context.
    pub async fn insert(&self, access: Access, insert: Insert) -> Result<Summary, Error> {
        self.insert_in(access, insert, &Context::current()).await
    }

    /// [`Self::insert`], its span a child of `parent`.
    pub async fn insert_in(
        &self,
        access: Access,
        insert: Insert,
        parent: &Context,
    ) -> Result<Summary, Error> {
        let Insert {
            table,
            columns,
            rows,
            settings,
            query_id,
        } = insert;
        let mut span = self.start_named(format!("INSERT {table}"), None, parent);
        span.span
            .set_attribute(KeyValue::new(attr::DB_COLLECTION_NAME, table.clone()));
        let result = async {
            let mut q = Query::new("");
            q.settings = settings;
            q.query_id = query_id;
            let req = self.request(access, q)?;
            let client = self.reach()?.client.clone();
            self.lifecycle
                .run(async move { client.insert(req, &table, &columns, &rows).await })
                .await
                .map_err(|_| Error::Unavailable("the runtime is shut down".into()))?
        }
        .await;
        match &result {
            Ok(s) => {
                span.query_id(&s.query_id);
                span.end(Ok(()), s.written_rows);
            }
            Err(e) => span.end(Err(e), 0),
        }
        result
    }

    fn start(&self, sql: &str, parent: &Context) -> CallSpan {
        let info = crate::postgres::query_info(sql);
        let summary = info.as_ref().and_then(|i| i.summary.clone());
        let name = summary.clone().unwrap_or_else(|| self.name.to_string());
        let mut span = self.start_named(name, summary, parent);
        if let Some(info) = info {
            span.span
                .set_attribute(KeyValue::new(attr::DB_QUERY_TEXT, info.text));
        }
        span
    }

    fn start_named(&self, name: String, summary: Option<String>, parent: &Context) -> CallSpan {
        let mut attrs = vec![
            KeyValue::new(attr::DB_SYSTEM_NAME, value::db_system_name::CLICKHOUSE),
            KeyValue::new(attr::DB_NAMESPACE, self.name.to_string()),
        ];
        if let Some(summary) = summary {
            attrs.push(KeyValue::new(attr::DB_QUERY_SUMMARY, summary));
        }
        if let Ok(reach) = &self.reach {
            attrs.push(KeyValue::new(attr::SERVER_ADDRESS, reach.host.clone()));
            attrs.push(KeyValue::new(attr::SERVER_PORT, i64::from(reach.port)));
        }
        let tracer = &self.instruments.tracer;
        let span = tracer
            .span_builder(name)
            .with_kind(SpanKind::Client)
            .with_attributes(attrs.clone())
            .start_with_context(tracer, parent);
        CallSpan {
            span,
            durations: self.instruments.durations.clone(),
            started: Instant::now(),
            attrs,
        }
    }
}

/// The rows a call returned or wrote: OpenTelemetry's
/// `db.response.returned_rows`, which isn't stable upstream yet, so isn't in
/// Encore's generated conventions (`semconv/model`).
const DB_RESPONSE_RETURNED_ROWS: &str = "db.response.returned_rows";

/// A call's span and its duration.
struct CallSpan {
    span: Span,
    durations: Option<Histogram<f64>>,
    started: Instant,
    /// The duration's attributes: the span's, but the query text.
    attrs: Vec<KeyValue>,
}

impl CallSpan {
    fn query_id(&mut self, id: &str) {
        if !id.is_empty() {
            self.span
                .set_attribute(KeyValue::new("clickhouse.query_id", id.to_string()));
        }
    }

    fn end(mut self, result: Result<(), &Error>, rows: u64) {
        match result {
            Ok(()) => {
                self.span.set_status(Status::Ok);
                if rows > 0 {
                    self.span
                        .set_attribute(KeyValue::new(DB_RESPONSE_RETURNED_ROWS, rows as i64));
                }
            }
            Err(err) => {
                let error_type = err.kind().to_string();
                self.span
                    .set_attribute(KeyValue::new(attr::ERROR_TYPE, error_type.clone()));
                self.attrs.push(KeyValue::new(attr::ERROR_TYPE, error_type));
                if let Some(code) = err.code() {
                    self.span.set_attribute(KeyValue::new(
                        attr::DB_RESPONSE_STATUS_CODE,
                        code.to_string(),
                    ));
                    self.attrs.push(KeyValue::new(
                        attr::DB_RESPONSE_STATUS_CODE,
                        code.to_string(),
                    ));
                }
                self.span.set_status(Status::error(err.to_string()));
            }
        }
        if let Some(durations) = &self.durations {
            let cx = Context::new().with_remote_span_context(self.span.span_context().clone());
            let _guard = cx.attach();
            durations.record(self.started.elapsed().as_secs_f64(), &self.attrs);
        }
        self.span.end();
    }
}

/// A query's rows. Its span ends with the last row, an error, or when it is
/// dropped, which also stops a read-only query on the server.
pub struct Rows {
    inner: encore_clickhouse::Rows,
    span: Option<CallSpan>,
    rows: u64,
    token: tokio_util::sync::CancellationToken,
}

impl std::fmt::Debug for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rows")
            .field("columns", self.inner.columns())
            .finish_non_exhaustive()
    }
}

impl Rows {
    pub fn columns(&self) -> &Arc<[Column]> {
        self.inner.columns()
    }

    /// The query's id on the server.
    pub fn query_id(&self) -> &str {
        &self.inner.summary().query_id
    }

    /// The next row's values, in column order.
    pub async fn next(&mut self) -> Result<Option<Vec<Value>>, Error> {
        let result = tokio::select! {
            biased;
            _ = self.token.cancelled() => Err(Error::Unavailable("the runtime is shut down".into())),
            r = self.inner.next() => r,
        };
        match &result {
            Ok(Some(_)) => self.rows += 1,
            Ok(None) => {
                if let Some(span) = self.span.take() {
                    span.end(Ok(()), self.rows);
                }
            }
            Err(e) => {
                if let Some(span) = self.span.take() {
                    span.end(Err(e), self.rows);
                }
            }
        }
        result
    }

    /// Deliver rows until `push` returns false or the stream ends. Return
    /// true at end of stream, even if the batch contains rows.
    ///
    /// Hand back the first batch as soon as the server pauses, so a caller
    /// reading just the first row can close the query promptly. Fill later
    /// batches to amortize crossing into the host during a full scan.
    pub async fn read_batch(
        &mut self,
        mut push: impl FnMut(Vec<Value>) -> bool,
    ) -> Result<bool, Error> {
        if self.rows == 0 {
            let Some(row) = self.next().await? else {
                return Ok(true);
            };
            if !push(row) {
                return Ok(false);
            }
            // Poll the rest of the first batch once. A pending read keeps
            // the bytes of a partial row for the next batch.
            return self.fill_batch(push).now_or_never().unwrap_or(Ok(false));
        }
        self.fill_batch(push).await
    }

    async fn fill_batch(
        &mut self,
        mut push: impl FnMut(Vec<Value>) -> bool,
    ) -> Result<bool, Error> {
        while let Some(row) = self.next().await? {
            if !push(row) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Every remaining row.
    pub async fn collect(mut self) -> Result<Vec<Vec<Value>>, Error> {
        let mut out = Vec::new();
        while let Some(r) = self.next().await? {
            out.push(r);
        }
        Ok(out)
    }
}

impl Drop for Rows {
    fn drop(&mut self) {
        if let Some(span) = self.span.take() {
            span.end(Ok(()), self.rows);
        }
    }
}
