//! The daemon's local telemetry store.
//!
//! One SQLite database per `(app, namespace)` under the cache dir holds what an
//! app has done locally, in the OTLP data model: its spans and their payload
//! events, its log records — the lines its services logged and the events the
//! daemon observed (a unit changing state, a request passing the proxy, a
//! reload) — and the last hour of its metric points. Nothing of it is kept in
//! memory: a client that joins late reads what it missed from here, and one
//! that follows reads what is new.
//!
//! The CLI-owned OTLP server (see [`super::run::resources`]) stores all valid
//! spans and payload events directly and routes metrics through [`MetricStoreSink`].
//! The app's hub (see [`super::workspace`]) appends log records. Spans and log records draw sequence numbers from one counter,
//! so a single number is a cursor into everything: "what happened after 4812"
//! has one answer.
//!
//! Every handle to the same file within the process shares one writer
//! connection and one counter (see [`TraceStore::open`]); reads go through a
//! second connection, which SQLite's WAL lets run beside a write.

mod attributes;
mod cache_calls;
mod logs;
mod metrics;
mod receiver;
pub(crate) use receiver::{LocalTelemetryReceiver, spawn_local_receiver};

pub use attributes::{
    ALL_VALUES_UP_TO, AttributeCursor, AttributeKeyRow, AttributeQuery, InvalidAttributeCursor,
    Signal, VALUES_PER_KEY, sample,
};
pub use cache_calls::CacheCallQuery;
pub(crate) use logs::OUTPUT_EVENT;
pub(crate) use logs::now_nanos;
pub use logs::{LogQuery, LogRow, LogScan, NewLog};
use metrics::SERVICE_NAME;
pub(crate) use metrics::is_encore_scope;
pub(crate) use metrics::json as value_json;
pub use metrics::{
    Distribution, ENCORE_SCOPE, KEEP_NANOS as KEEP_METRICS_NANOS, MetricDescriptor, MetricKind,
    MetricQuery, MetricStoreSink, PointValue, SeriesAttribute, SeriesRow, Window, WindowStats,
};

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use encore_migrate::rusqlite::{self, Connection, OptionalExtension, Transaction, params};
use encore_migrate::{
    EmbeddedMigration, EmbeddedSource, MigrateError, Migrator, Mode, SqliteDriver, SqliteOptions,
};
use encore_telemetry::otlp::common::v1::{AnyValue, KeyValue, any_value};
use encore_telemetry::otlp::items::{Item, LogItem, Origin, SpanId, SpanItem, TraceId};
use encore_telemetry::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use encore_telemetry::otlp::resource::v1::Resource;
use encore_telemetry::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, span::SpanKind, status};
use encore_telemetry::scope;
use encore_telemetry::semconv::attr as semattr;
use encore_telemetry::semconv::value as semval;
use prost::Message;

/// The version-tracking table, matching the management DB's convention.
const VERSION_TABLE: &str = "encore_schema_migrations";

/// Historical scope of the span a `Call` roots its request's trace at.
const LEGACY_CALL_SCOPE: &str = "encore-call";

/// The maximum number of traces retained; older ones are garbage-collected.
const MAX_TRACES: u64 = 2_000;

/// The maximum number of payload events retained, newest first; those of
/// collected traces go with them.
const MAX_PAYLOAD_EVENTS: u64 = 100_000;

/// The traces a page lists when its query names no limit.
const DEFAULT_PAGE_SIZE: u32 = 50;

/// Garbage-collect after this many insert batches.
const GC_EVERY_BATCHES: u64 = 64;

/// How many spans listing traces with an attribute filter reads at most
/// (fewer in tests, to reach it).
const MAX_SCANNED_SPANS: usize = if cfg!(test) { 6 } else { 100_000 };

/// How many traces listing them with an attribute filter considers at a
/// time.
const TRACE_SCAN_PAGE: u32 = 200;

#[derive(Debug, thiserror::Error)]
pub enum TraceStoreError {
    #[error("create trace store directory: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("migrate trace database: {0}")]
    Migrate(#[from] MigrateError),
    #[error("invalid stored span: {0}")]
    Decode(#[from] prost::DecodeError),
}

/// Which traces [`TraceStore::list_traces`] lists, newest first.
#[derive(Debug, Clone, Default)]
pub struct TraceQuery<'a> {
    /// At most this many; 0 for [`DEFAULT_PAGE_SIZE`].
    pub limit: u32,
    /// Only those of this checkout and those of none (stored before traces
    /// were told apart by checkout); `None` for every trace.
    pub workspace: Option<&'a str>,
    pub filter: TraceFilter,
    /// Only those after this cursor, the previous page's last.
    pub before: Option<TraceCursor>,
}

/// What a listed trace must be. Every field set must hold.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TraceFilter {
    /// The service that handled it.
    pub service: Option<String>,
    /// One of its routes (see [`TraceSummaryRow::route`]); any when empty.
    pub routes: Vec<String>,
    /// It failed.
    pub errors_only: bool,
    /// It lasted at least this long.
    pub min_duration_nanos: Option<u64>,
    /// Its id, in hex, contains this, whatever the case.
    pub trace_id: Option<String>,
    /// Each of these attributes, valued as text (see [`attribute_text`]),
    /// is a span's of it (the span's own, its scope's or its resource's) or
    /// a line's logged in it (its own, or its service as `service.name`).
    /// Read by decoding its spans and lines, at most [`MAX_SCANNED_SPANS`] of
    /// a page.
    pub attributes: Vec<(String, String)>,
    /// It started at or after this time. Traces are listed newest first, so
    /// one that names attributes reads no further back than this.
    pub since_unix_nanos: Option<u64>,
}

/// A page of traces, newest first.
#[derive(Debug, Clone, PartialEq)]
pub struct TracePage {
    pub traces: Vec<TraceSummaryRow>,
    /// Where the next page starts; none when this is the last. A page an
    /// attribute filter stopped reading early ends where it stopped.
    pub next: Option<TraceCursor>,
}

/// A position in the newest-first order of traces: by start, then by id.
/// Traces stored since do not move it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceCursor {
    pub started_at_unix_nanos: u64,
    pub trace_id: TraceId,
}

impl TraceCursor {
    fn of(row: &TraceSummaryRow) -> Self {
        TraceCursor {
            started_at_unix_nanos: row.started_at_unix_nanos,
            trace_id: row.trace_id,
        }
    }
}

impl std::fmt::Display for TraceCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.started_at_unix_nanos, self.trace_id)
    }
}

/// A cursor that is not one [`TraceCursor`] wrote.
#[derive(Debug, PartialEq, thiserror::Error)]
#[error("invalid trace cursor {0:?}")]
pub struct InvalidCursor(String);

impl std::str::FromStr for TraceCursor {
    type Err = InvalidCursor;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidCursor(s.to_string());
        let (started, id) = s.split_once('-').ok_or_else(invalid)?;
        let started_at_unix_nanos = started.parse().map_err(|_| invalid())?;
        let mut trace_id = [0; 16];
        hex::decode_to_slice(id, &mut trace_id).map_err(|_| invalid())?;
        Ok(TraceCursor {
            started_at_unix_nanos,
            trace_id: TraceId(trace_id),
        })
    }
}

/// A row in the trace-list view.
#[derive(Debug, Clone, PartialEq)]
pub struct TraceSummaryRow {
    pub trace_id: TraceId,
    /// The service that handled the root's request (see
    /// [`handling_span`]).
    pub service_name: String,
    pub root_name: String,
    pub started_at_unix_nanos: u64,
    pub duration_nanos: u64,
    pub is_error: bool,
    pub span_count: u64,
    /// The lines its services logged in it.
    pub log_count: u64,
    /// Its payload events: content its spans captured.
    pub payload_count: u64,
    /// The `http.response.status_code` of its root; 0 without one.
    pub status_code: u32,
    /// The `http.route` of the span that handled the root's request (see
    /// [`handling_span`]), else the root's; empty when neither has one.
    pub route: String,
    /// What the root handled. It and the fields after it are read from the
    /// trace's spans' attributes when it is listed, not stored (see
    /// [`read_request`]).
    pub kind: TraceKind,
    /// The `http.request.method` of its root; empty without one.
    pub method: String,
    /// The `url.path` of the span that handled the root's request, else the
    /// root's; empty when neither has one.
    pub path: String,
    /// A gRPC call's status (`encore.grpc.status_code`), as `route` is
    /// found; `None` without one.
    pub grpc_status_code: Option<u32>,
    /// A GraphQL request's operation, as `route` is found; `None` but for a
    /// GraphQL request.
    pub graphql: Option<GraphqlOperation>,
    /// The gateway the request came in through (its root's
    /// `encore.gateway.name`); empty when it came another way.
    pub gateway: String,
    /// Who made the request; `None` when the trace is no request.
    pub caller: Option<TraceCaller>,
}

/// Who made a trace's request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraceCaller {
    pub kind: CallerKind,
    /// The client a call the daemon made was made for, as its span names it
    /// (`encore.call.client.name`); empty for the dashboard and for an
    /// external caller.
    pub name: String,
    /// The request's `user_agent.original`; empty without one.
    pub user_agent: String,
}

/// What made a trace's request: a client of the daemon it was called for,
/// or something outside the daemon.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CallerKind {
    #[default]
    External,
    Dashboard,
    Mcp,
    Cli,
}

impl CallerKind {
    /// How `traces_list` writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            CallerKind::External => "external",
            CallerKind::Dashboard => "dashboard",
            CallerKind::Mcp => "mcp",
            CallerKind::Cli => "cli",
        }
    }
}

/// What a trace's root handled.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TraceKind {
    /// Not known: a span with no request, as a service's startup's.
    #[default]
    Unspecified,
    Http,
    Grpc,
    Graphql,
    /// A Pub/Sub message delivered to a subscription.
    Pubsub,
}

impl TraceKind {
    /// How `traces_list` writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            TraceKind::Unspecified => "",
            TraceKind::Http => "http",
            TraceKind::Grpc => "grpc",
            TraceKind::Graphql => "graphql",
            TraceKind::Pubsub => "pubsub",
        }
    }
}

/// The GraphQL operation a request ran, as its span recorded it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphqlOperation {
    /// `query`, `mutation` or `subscription`; empty when not read.
    pub operation_type: String,
    /// Empty for an anonymous operation.
    pub name: String,
    /// The errors its response listed; `None` when not read.
    pub error_count: Option<u32>,
}

/// One stored trace, grouped by resource.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredTrace {
    pub resource_spans: Vec<ResourceSpans>,
    /// Its payload events and the lines its services logged in it, ordered
    /// by time.
    pub resource_logs: Vec<ResourceLogs>,
}

/// The per-`(app, namespace)` trace database path, mirroring the object-storage
/// emulator's data-dir shape: `<cache>/encore/traces/<app>/<namespace>/traces.db`.
/// The app's key and the namespace are directory names, as the object
/// store's are (see [`data_dir_name`](crate::daemon::run::namespace::data_dir_name)).
///
/// In tests, under a directory of the test process's own: tests run as
/// processes side by side (nextest), many with the same app, and a database
/// is only ever opened by one process at a time — the daemon's.
pub fn trace_db_path(app_name: &str, namespace: &str) -> PathBuf {
    use crate::daemon::run::namespace::data_dir_name;
    traces_dir()
        .join(data_dir_name(app_name))
        .join(data_dir_name(namespace))
        .join("traces.db")
}

#[cfg(not(test))]
fn traces_dir() -> PathBuf {
    encore_lib::paths::cache_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("encore"))
        .join("traces")
}

#[cfg(test)]
fn traces_dir() -> PathBuf {
    std::env::temp_dir()
        .join(format!("encore-test-{}", std::process::id()))
        .join("traces")
}

/// A handle to a telemetry database. Cheap to clone: every clone, and every
/// handle [`open`](Self::open)ed on the same file, shares one writer connection
/// and one sequence counter. Methods block; call them from a blocking-friendly
/// context.
#[derive(Clone)]
pub struct TraceStore {
    inner: Arc<Inner>,
}

struct Inner {
    /// The writer. Everything that changes the database goes through it, one
    /// transaction at a time, which is what makes sequence order commit order.
    conn: Arc<Mutex<Connection>>,
    /// A second connection for queries, so a reader never waits behind a
    /// write. `None` for an in-memory database, which a second connection
    /// could not see.
    reader: Option<Mutex<Connection>>,
    batches: AtomicU64,
    metric_exports: AtomicU64,
    /// The last sequence number handed out.
    seq: AtomicU64,
    /// The last sequence number committed. A follower waits on this rather
    /// than polling.
    committed: tokio::sync::watch::Sender<u64>,
}

/// The stores open in this process, by file, so that two handles on one file
/// are the same store. Two writers would each count sequence numbers on their
/// own, and a follower of one would never hear of what the other wrote.
static OPEN: Mutex<Option<HashMap<PathBuf, Weak<Inner>>>> = Mutex::new(None);

/// Held while a store is opened: two tasks opening one file together would
/// both migrate it, and the one that loses the race for the write lock fails
/// ("database is locked") rather than waiting for it. Opening is rare, so
/// one lock for every file.
static OPENING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

impl std::fmt::Debug for TraceStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TraceStore")
    }
}

impl TraceStore {
    /// Opens (creating if necessary) the telemetry database at `path`, applying
    /// pragmas and pending schema migrations. A file already open in this
    /// process is not opened again: the handle joins the store that has it.
    pub async fn open(path: &Path) -> Result<Self, TraceStoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let key = encore_lib::paths::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if let Some(inner) = Self::already_open(&key) {
            return Ok(Self { inner });
        }
        let _opening = OPENING.lock().await;
        // Opened while this waited for its turn.
        if let Some(inner) = Self::already_open(&key) {
            return Ok(Self { inner });
        }
        let store = Self::from_connection(Connection::open(path)?, Some(path)).await?;
        // The file exists now, so its canonical path may differ from the one
        // looked up with above.
        let key = encore_lib::paths::canonicalize(path).unwrap_or(key);
        let mut open = OPEN.lock().expect("trace store registry poisoned");
        let open = open.get_or_insert_with(HashMap::new);
        open.retain(|_, inner| inner.strong_count() > 0);
        // Another task opened it while this one was migrating: theirs wins, so
        // that there is still only one.
        if let Some(inner) = open.get(&key).and_then(Weak::upgrade) {
            return Ok(Self { inner });
        }
        open.insert(key, Arc::downgrade(&store.inner));
        Ok(store)
    }

    fn already_open(key: &Path) -> Option<Arc<Inner>> {
        OPEN.lock()
            .expect("trace store registry poisoned")
            .as_ref()?
            .get(key)?
            .upgrade()
    }

    /// Opens an in-memory database (for tests).
    pub async fn in_memory() -> Result<Self, TraceStoreError> {
        Self::from_connection(Connection::open_in_memory()?, None).await
    }

    async fn from_connection(
        conn: Connection,
        path: Option<&Path>,
    ) -> Result<Self, TraceStoreError> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")?;

        let conn = Arc::new(Mutex::new(conn));
        migrate(conn.clone()).await?;
        // The counter's own row is the floor; the tables are consulted too, so
        // a database written by a version that kept no such row still counts
        // on from its newest span.
        let seq: i64 = conn
            .lock()
            .expect("trace store connection mutex poisoned")
            .query_row(
                "SELECT MAX((SELECT COALESCE(MAX(last), 0) FROM seq),
                            (SELECT COALESCE(MAX(seq), 0) FROM spans),
                            (SELECT COALESCE(MAX(seq), 0) FROM logs))",
                [],
                |row| row.get(0),
            )?;
        let reader = match path {
            Some(path) => {
                let reader = Connection::open_with_flags(
                    path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                        | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                reader.busy_timeout(Duration::from_secs(5))?;
                Some(Mutex::new(reader))
            }
            None => None,
        };
        let store = Self {
            inner: Arc::new(Inner {
                conn,
                reader,
                batches: AtomicU64::new(0),
                metric_exports: AtomicU64::new(0),
                seq: AtomicU64::new(seq as u64),
                committed: tokio::sync::watch::Sender::new(seq as u64),
            }),
        };
        // What a previous daemon left behind is as old as it will ever be.
        store.gc_logs()?;
        store.gc_metrics()?;
        Ok(store)
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.inner
            .conn
            .lock()
            .expect("trace store connection mutex poisoned")
    }

    /// The connection queries run on: the reader when there is one.
    fn reader(&self) -> MutexGuard<'_, Connection> {
        match &self.inner.reader {
            Some(reader) => reader.lock().expect("trace store reader mutex poisoned"),
            None => self.conn(),
        }
    }

    /// Hands out the next `n` sequence numbers, returning the first, and
    /// records the new high-water mark in `tx`. Call it with the writer held,
    /// inside the transaction that uses the numbers.
    fn take_seq(&self, tx: &Transaction<'_>, n: u64) -> Result<u64, TraceStoreError> {
        let first = self.inner.seq.fetch_add(n, Ordering::Relaxed) + 1;
        tx.execute(
            "INSERT INTO seq (id, last) VALUES (1, ?1)
             ON CONFLICT (id) DO UPDATE SET last = excluded.last",
            params![(first + n - 1) as i64],
        )?;
        Ok(first)
    }

    /// Tells followers that everything up to the last number handed out is
    /// committed. Call it once the transaction is.
    fn publish(&self) {
        let last = self.inner.seq.load(Ordering::Relaxed);
        self.inner.committed.send_if_modified(|seen| {
            let moved = *seen < last;
            *seen = (*seen).max(last);
            moved
        });
    }

    /// The last sequence number committed: the cursor that means "now".
    pub fn cursor(&self) -> u64 {
        *self.inner.committed.borrow()
    }

    /// Resolves whenever something is committed. The value is the last
    /// sequence number committed.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<u64> {
        self.inner.committed.subscribe()
    }

    /// Stores spans and payload events, occasionally garbage-collecting old
    /// traces. A span already stored is kept. Any other log record is not
    /// the store's to keep: the hub appends those. They are no workspace's
    /// (see [`insert_for`](Self::insert_for)).
    pub fn insert(&self, items: &[Item]) -> Result<(), TraceStoreError> {
        self.insert_for("", items)
    }

    /// [`insert`](Self::insert), for the checkout `workspace`: the spans are
    /// its, and so is a trace whose root span is.
    pub fn insert_for(&self, workspace: &str, items: &[Item]) -> Result<(), TraceStoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let mut touched = BTreeSet::new();
        let mut resources: HashMap<*const Origin, i64> = HashMap::new();

        let first = match items.len() {
            0 => 0,
            n => self.take_seq(&tx, n as u64)?,
        };
        for (i, item) in items.iter().enumerate() {
            let origin = match item {
                Item::Span(s) => &s.origin,
                Item::Log(l) if l.is_payload() => &l.origin,
                Item::Log(_) => continue,
            };
            let key = Arc::as_ptr(origin);
            let resource_id = match resources.get(&key) {
                Some(id) => *id,
                None => {
                    let id = resource_id(&tx, origin)?;
                    resources.insert(key, id);
                    id
                }
            };
            let seq = first + i as u64;
            match item {
                Item::Span(s) => {
                    insert_span(&tx, s, resource_id, seq, workspace)?;
                    // Summaries depend only on spans. Payloads are counted when listing traces.
                    touched.insert(s.trace_id);
                }
                Item::Log(l) => insert_payload_event(&tx, l, resource_id, seq)?,
            }
        }
        for trace_id in &touched {
            refresh_summary(&tx, trace_id)?;
        }
        tx.commit()?;
        // Still holding the writer, so the counter is exactly what is committed.
        self.publish();
        drop(conn);

        if !items.is_empty()
            && self
                .inner
                .batches
                .fetch_add(1, Ordering::Relaxed)
                .is_multiple_of(GC_EVERY_BATCHES)
        {
            self.gc()?;
        }
        Ok(())
    }

    /// Deletes all but the newest [`MAX_TRACES`] traces and
    /// [`MAX_PAYLOAD_EVENTS`] payload events.
    pub fn gc(&self) -> Result<(), TraceStoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "CREATE TEMP TABLE IF NOT EXISTS gc_traces (trace_id BLOB PRIMARY KEY)",
            [],
        )?;
        tx.execute(
            "INSERT INTO gc_traces SELECT trace_id FROM trace_summaries
             ORDER BY started_at_unix_nanos DESC LIMIT -1 OFFSET ?1",
            params![MAX_TRACES as i64],
        )?;
        tx.execute(
            "DELETE FROM spans WHERE trace_id IN (SELECT trace_id FROM gc_traces)",
            [],
        )?;
        tx.execute(
            "DELETE FROM payload_events WHERE trace_id IN (SELECT trace_id FROM gc_traces)",
            [],
        )?;
        tx.execute(
            "DELETE FROM cache_calls WHERE trace_id IN (SELECT trace_id FROM gc_traces)",
            [],
        )?;
        tx.execute(
            "DELETE FROM trace_summaries WHERE trace_id IN (SELECT trace_id FROM gc_traces)",
            [],
        )?;
        tx.execute("DELETE FROM gc_traces", [])?;
        tx.execute(
            "DELETE FROM payload_events WHERE id IN (
                 SELECT id FROM payload_events ORDER BY time_unix_nanos DESC LIMIT -1 OFFSET ?1
             )",
            params![MAX_PAYLOAD_EVENTS as i64],
        )?;
        delete_unused_resources(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// A page of the traces `query` asks for, most recent first.
    pub fn list_traces(&self, query: &TraceQuery<'_>) -> Result<TracePage, TraceStoreError> {
        let limit = match query.limit {
            0 => DEFAULT_PAGE_SIZE,
            n => n,
        } as usize;
        let conn = self.reader();
        let wanted = &query.filter.attributes;
        let since = query.filter.since_unix_nanos.unwrap_or(0);
        if wanted.is_empty() {
            // One more than asked for says whether there is a next page.
            let mut traces = summaries(&conn, query, query.before, limit as i64 + 1, true)?;
            // Newest first: the first that is too old ends them.
            let recent = traces
                .iter()
                .take_while(|row| row.started_at_unix_nanos >= since)
                .count();
            let more = traces.len() > limit && recent > limit;
            traces.truncate(limit.min(recent));
            for row in &mut traces {
                read_request(&conn, row)?;
            }
            let next = traces.last().filter(|_| more).map(TraceCursor::of);
            return Ok(TracePage { traces, next });
        }

        let mut traces = Vec::new();
        let mut resources: HashMap<i64, Vec<(String, String)>> = HashMap::new();
        let mut scanned = 0;
        let mut before = query.before;
        loop {
            // Counted only once kept.
            let page = summaries(&conn, query, before, TRACE_SCAN_PAGE.into(), false)?;
            let read = page.len();
            for row in page {
                if traces.len() == limit {
                    let next = traces.last().map(TraceCursor::of);
                    return Ok(TracePage { traces, next });
                }
                // Newest first: the rest are older still.
                if row.started_at_unix_nanos < since {
                    return Ok(TracePage { traces, next: None });
                }
                let cursor = TraceCursor::of(&row);
                let (has, spans) = trace_has(
                    &conn,
                    &row.trace_id,
                    query.workspace,
                    wanted,
                    &mut resources,
                )?;
                scanned += spans;
                if has {
                    let (log_count, payload_count) = counts(&conn, &row.trace_id)?;
                    let mut row = TraceSummaryRow {
                        log_count,
                        payload_count,
                        ..row
                    };
                    read_request(&conn, &mut row)?;
                    traces.push(row);
                }
                if scanned >= MAX_SCANNED_SPANS {
                    return Ok(TracePage {
                        traces,
                        next: Some(cursor),
                    });
                }
                before = Some(cursor);
            }
            if read < TRACE_SCAN_PAGE as usize {
                return Ok(TracePage { traces, next: None });
            }
        }
    }

    /// One trace's spans, ordered by start, and its payload events and the
    /// lines its services logged in it, ordered by time. A line is under a
    /// resource naming only its service, in a scope naming its logger.
    /// `None` if the trace is unknown.
    pub fn get_trace(&self, trace_id: &TraceId) -> Result<Option<StoredTrace>, TraceStoreError> {
        let conn = self.reader();
        let id = trace_id.0.as_slice();
        let mut stmt = conn.prepare(
            "SELECT r.resource, r.scope, s.span
             FROM spans s JOIN resources r ON r.id = s.resource_id
             WHERE s.trace_id = ?1
             ORDER BY s.start_unix_nanos, s.seq",
        )?;
        let rows = stmt
            .query_map(params![id], |row| {
                Ok((
                    row.get::<_, Vec<u8>>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        // Payload events under their resource; lines under their service's,
        // in their logger's scope.
        let mut stmt = conn.prepare(
            "SELECT r.resource, r.scope, p.record, NULL, p.time_unix_nanos, p.seq
             FROM payload_events p JOIN resources r ON r.id = p.resource_id
             WHERE p.trace_id = ?1
             UNION ALL
             SELECT NULL, l.scope, l.record, l.service, l.time_unix_nanos, l.seq
             FROM logs l
             WHERE l.trace_id = ?1 AND l.event_name = ''
             ORDER BY 5, 6",
        )?;
        let log_rows = stmt
            .query_map(params![id], |row| {
                use encore_migrate::rusqlite::types::ValueRef;
                // A payload event's encoded scope, or a line's scope name.
                let scope = match row.get_ref(1)? {
                    ValueRef::Blob(scope) => scope.to_vec(),
                    ValueRef::Text(name) => line_scope(&String::from_utf8_lossy(name)),
                    _ => Vec::new(),
                };
                Ok((
                    row.get::<_, Option<Vec<u8>>>(0)?,
                    scope,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if rows.is_empty() && log_rows.is_empty() {
            return Ok(None);
        }

        let spans = rows
            .into_iter()
            .map(|(resource, scope, span)| Ok((resource, scope, Span::decode(span.as_slice())?)))
            .collect::<Result<Vec<_>, TraceStoreError>>()?;
        let records = log_rows
            .into_iter()
            .map(|(resource, scope, record, service)| {
                let resource = resource.unwrap_or_else(|| service_resource(service));
                let record = LogRecord::decode(record.as_slice())?;
                Ok((resource, scope, record))
            })
            .collect::<Result<Vec<_>, TraceStoreError>>()?;

        let resource_spans = by_resource(spans)
            .into_iter()
            .map(|(resource, scopes)| {
                let mut rs = ResourceSpans::decode(resource.as_slice())?;
                for (scope, spans) in scopes {
                    let mut ss = ScopeSpans::decode(scope.as_slice())?;
                    ss.spans = spans;
                    rs.scope_spans.push(ss);
                }
                Ok(rs)
            })
            .collect::<Result<Vec<_>, TraceStoreError>>()?;
        // Resources are stored as `ResourceSpans` and `ScopeSpans`, which share
        // their fields' numbers and types with `ResourceLogs` and `ScopeLogs`.
        let resource_logs = by_resource(records)
            .into_iter()
            .map(|(resource, scopes)| {
                let mut rl = ResourceLogs::decode(resource.as_slice())?;
                for (scope, log_records) in scopes {
                    let mut sl = ScopeLogs::decode(scope.as_slice())?;
                    sl.log_records = log_records;
                    rl.scope_logs.push(sl);
                }
                Ok(rl)
            })
            .collect::<Result<Vec<_>, TraceStoreError>>()?;
        Ok(Some(StoredTrace {
            resource_spans,
            resource_logs,
        }))
    }

    /// The number of stored payload events.
    #[cfg(test)]
    pub fn payload_event_count(&self) -> Result<u64, TraceStoreError> {
        let conn = self.reader();
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM payload_events", [], |row| row.get(0))?;
        Ok(count as u64)
    }

    /// The number of stored traces (for tests and diagnostics).
    pub fn trace_count(&self) -> Result<u64, TraceStoreError> {
        let conn = self.reader();
        let count: i64 =
            conn.query_row("SELECT COUNT(*) FROM trace_summaries", [], |row| row.get(0))?;
        Ok(count as u64)
    }
}

/// Up to `limit` of the traces `query` asks for but for its attributes,
/// most recent first, from `before` on; with their lines and payload events
/// counted if `counted`, else none.
fn summaries(
    conn: &Connection,
    query: &TraceQuery<'_>,
    before: Option<TraceCursor>,
    limit: i64,
    counted: bool,
) -> Result<Vec<TraceSummaryRow>, TraceStoreError> {
    let filter = &query.filter;
    let mut stmt = conn.prepare_cached(
        "SELECT t.trace_id, service_name, root_name, started_at_unix_nanos,
                duration_nanos, is_error, span_count,
                CASE WHEN ?10 THEN (SELECT COUNT(*) FROM logs l
                 WHERE l.trace_id = t.trace_id AND l.event_name = '') END,
                route,
                CASE WHEN ?10 THEN
                 (SELECT COUNT(*) FROM payload_events p WHERE p.trace_id = t.trace_id) END,
                status_code
         FROM trace_summaries t
         WHERE (?2 IS NULL OR workspace = ?2 OR workspace = '')
           AND (?3 IS NULL OR (started_at_unix_nanos, t.trace_id) < (?3, ?4))
           AND (?5 IS NULL OR service_name = ?5)
           AND (?6 IS NULL OR route IN (SELECT value FROM json_each(?6)))
           AND (NOT ?7 OR is_error)
           AND (?8 IS NULL OR duration_nanos >= ?8)
           AND (?9 IS NULL OR instr(hex(t.trace_id), upper(?9)) > 0)
         ORDER BY started_at_unix_nanos DESC, t.trace_id DESC
         LIMIT ?1",
    )?;
    let mut rows = stmt.query(params![
        limit,
        query.workspace,
        before.map(|c| c.started_at_unix_nanos as i64),
        before.map(|c| c.trace_id.0.to_vec()),
        filter.service,
        (!filter.routes.is_empty())
            .then(|| serde_json::Value::from(filter.routes.clone()).to_string()),
        filter.errors_only,
        filter
            .min_duration_nanos
            .map(|d| i64::try_from(d).unwrap_or(i64::MAX)),
        filter.trace_id,
        counted,
    ])?;
    let since = filter.since_unix_nanos.unwrap_or(0);
    let mut page = Vec::new();
    while let Some(row) = rows.next()? {
        let id = row.get_ref(0)?.as_blob().map_err(rusqlite::Error::from)?;
        let Some(trace_id) = TraceId::from_slice(id) else {
            continue;
        };
        let started_at_unix_nanos = row.get::<_, i64>(3)? as u64;
        page.push(TraceSummaryRow {
            trace_id,
            service_name: row.get(1)?,
            root_name: row.get(2)?,
            started_at_unix_nanos,
            duration_nanos: row.get::<_, i64>(4)? as u64,
            is_error: row.get::<_, i64>(5)? != 0,
            span_count: row.get::<_, i64>(6)? as u64,
            log_count: row.get::<_, Option<i64>>(7)?.unwrap_or_default() as u64,
            payload_count: row.get::<_, Option<i64>>(9)?.unwrap_or_default() as u64,
            status_code: row.get::<_, i64>(10)? as u32,
            route: row.get(8)?,
            // Read from its spans once listed (see `read_request`).
            kind: TraceKind::Unspecified,
            method: String::new(),
            path: String::new(),
            grpc_status_code: None,
            graphql: None,
            gateway: String::new(),
            caller: None,
        });
        // Newest first. Keep the first older row for list_traces to decide
        // the next cursor, but don't read the rest of the batch.
        if started_at_unix_nanos < since {
            break;
        }
    }
    Ok(page)
}

/// How many lines were logged in the trace `trace_id`, and how many payload
/// events it has.
fn counts(conn: &Connection, trace_id: &TraceId) -> Result<(u64, u64), TraceStoreError> {
    let (logs, payloads): (i64, i64) = conn
        .prepare_cached(
            "SELECT (SELECT COUNT(*) FROM logs WHERE trace_id = ?1 AND event_name = ''),
                    (SELECT COUNT(*) FROM payload_events WHERE trace_id = ?1)",
        )?
        .query_row(params![trace_id.0.as_slice()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    Ok((logs as u64, payloads as u64))
}

/// Whether each of `wanted` is an attribute of a span of the trace
/// `trace_id` (its own, its scope's or its resource's) or of a line logged
/// in it (its own, or its service as `service.name`), of `workspace`'s or
/// no checkout's when given, and how many of its spans and lines that took
/// reading. `resources` keeps the attributes of each resource row read, by
/// its id.
fn trace_has(
    conn: &Connection,
    trace_id: &TraceId,
    workspace: Option<&str>,
    wanted: &[(String, String)],
    resources: &mut HashMap<i64, Vec<(String, String)>>,
) -> Result<(bool, usize), TraceStoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT resource_id, span FROM spans
         WHERE trace_id = ?1 AND (?2 IS NULL OR workspace = ?2 OR workspace = '')",
    )?;
    // Stream both queries so a match can stop SQLite before it reads the rest of the trace.
    let mut spans = stmt.query(params![trace_id.0.as_slice(), workspace])?;
    let mut missing: Vec<&(String, String)> = wanted.iter().collect();
    let mut read = 0;
    while let Some(row) = spans.next()? {
        let resource = row.get::<_, i64>(0)?;
        let span = row.get_ref(1)?.as_blob().map_err(rusqlite::Error::from)?;
        read += 1;
        if let Entry::Vacant(entry) = resources.entry(resource) {
            entry.insert(resource_attributes(conn, resource)?);
        }
        let of_resource = &resources[&resource];
        let own = attribute_text(&Span::decode(span)?.attributes);
        missing.retain(|w| !own.contains(w) && !of_resource.contains(w));
        if missing.is_empty() {
            return Ok((true, read));
        }
    }
    let mut stmt = conn.prepare_cached(
        "SELECT service, record, scope FROM logs
         WHERE trace_id = ?1 AND event_name = ''
           AND (?2 IS NULL OR workspace = ?2 OR workspace = '')",
    )?;
    let mut lines = stmt.query(params![trace_id.0.as_slice(), workspace])?;
    while let Some(row) = lines.next()? {
        let service = row.get_ref(0)?.as_str().map_err(rusqlite::Error::from)?;
        let record = row.get_ref(1)?.as_blob().map_err(rusqlite::Error::from)?;
        let scope = row.get_ref(2)?.as_str().map_err(rusqlite::Error::from)?;
        read += 1;
        let own = logs::record_attributes(record);
        missing.retain(|(key, value)| !logs::line_has(service, scope, &own, key, value));
        if missing.is_empty() {
            return Ok((true, read));
        }
    }
    Ok((false, read))
}

/// The attributes of the resource row `id`: its resource's and its
/// instrumentation scope's, valued as text.
fn resource_attributes(
    conn: &Connection,
    id: i64,
) -> Result<Vec<(String, String)>, TraceStoreError> {
    let (resource, scope): (Vec<u8>, Vec<u8>) = conn
        .prepare_cached("SELECT resource, scope FROM resources WHERE id = ?1")?
        .query_row(params![id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    let resource = ResourceSpans::decode(resource.as_slice())?;
    let scope = ScopeSpans::decode(scope.as_slice())?;
    let mut attributes = attribute_text(resource.resource.as_ref().map_or(&[], |r| &r.attributes));
    attributes.extend(attribute_text(
        scope.scope.as_ref().map_or(&[], |s| &s.attributes),
    ));
    Ok(attributes)
}

/// `attributes` as `(key, value)` text pairs: a string value as it is,
/// anything else as JSON would write it.
fn attribute_text(attributes: &[KeyValue]) -> Vec<(String, String)> {
    attributes
        .iter()
        .map(|kv| {
            let value = kv.value.as_ref().map(metrics::text).unwrap_or_default();
            (kv.key.clone(), value)
        })
        .collect()
}

/// Encoded resource rows grouped by resource, then scope, with their items, in
/// order of first appearance.
type ByResource<T> = Vec<(Vec<u8>, Vec<(Vec<u8>, Vec<T>)>)>;

fn by_resource<T>(rows: Vec<(Vec<u8>, Vec<u8>, T)>) -> ByResource<T> {
    let mut groups: ByResource<T> = Vec::new();
    for (resource, scope, item) in rows {
        let i = match groups.iter().position(|(r, _)| *r == resource) {
            Some(i) => i,
            None => {
                groups.push((resource, Vec::new()));
                groups.len() - 1
            }
        };
        let scopes = &mut groups[i].1;
        match scopes.iter_mut().find(|(s, _)| *s == scope) {
            Some((_, items)) => items.push(item),
            None => scopes.push((scope, vec![item])),
        }
    }
    groups
}

/// An encoded resource row naming only `service`, or nothing when empty.
fn service_resource(service: Option<String>) -> Vec<u8> {
    let resource = service.filter(|s| !s.is_empty()).map(|service| Resource {
        attributes: vec![KeyValue {
            key: "service.name".into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(service)),
            }),
        }],
        ..Default::default()
    });
    ResourceSpans {
        resource,
        ..Default::default()
    }
    .encode_to_vec()
}

/// An encoded scope row named `name`, or naming nothing when empty.
fn line_scope(name: &str) -> Vec<u8> {
    ScopeSpans {
        scope: (!name.is_empty()).then(|| {
            encore_telemetry::otlp::common::v1::InstrumentationScope {
                name: name.to_string(),
                ..Default::default()
            }
        }),
        ..Default::default()
    }
    .encode_to_vec()
}

/// Deletes the resource rows no span or payload event refers to.
fn delete_unused_resources(tx: &Transaction<'_>) -> Result<(), TraceStoreError> {
    // Resources are shared across many traces. If the last few inserts
    // account for them all, SQLite can skip building the full set of IDs.
    // Always check the full history before deleting a resource absent from
    // those recent rows. Both resource_id columns are NOT NULL.
    const RECENT_ROWS: i64 = 256;
    tx.prepare_cached(
        "DELETE FROM resources
         WHERE id NOT IN (SELECT resource_id FROM spans ORDER BY rowid DESC LIMIT ?1)
           AND id NOT IN (SELECT resource_id FROM payload_events ORDER BY id DESC LIMIT ?1)
           AND id NOT IN (
               SELECT resource_id FROM spans UNION ALL SELECT resource_id FROM payload_events
           )",
    )?
    .execute([RECENT_ROWS])?;
    Ok(())
}

/// The id of `origin`'s resource row, inserting it if new.
fn resource_id(tx: &Transaction<'_>, origin: &Origin) -> Result<i64, TraceStoreError> {
    let resource = ResourceSpans {
        resource: origin.resource.clone(),
        scope_spans: Vec::new(),
        schema_url: origin.resource_schema_url.clone(),
    }
    .encode_to_vec();
    let scope = ScopeSpans {
        scope: origin.scope.clone(),
        spans: Vec::new(),
        schema_url: origin.scope_schema_url.clone(),
    }
    .encode_to_vec();
    tx.execute(
        "INSERT INTO resources (resource, scope, service_name) VALUES (?1, ?2, ?3)
         ON CONFLICT (resource, scope) DO NOTHING",
        params![resource, scope, origin.service_name],
    )?;
    Ok(tx.query_row(
        "SELECT id FROM resources WHERE resource = ?1 AND scope = ?2",
        params![resource, scope],
        |row| row.get(0),
    )?)
}

fn insert_span(
    tx: &Transaction<'_>,
    item: &SpanItem,
    resource_id: i64,
    seq: u64,
    workspace: &str,
) -> Result<(), TraceStoreError> {
    let span = &item.span;
    let parent = SpanId::from_slice(&span.parent_span_id).map(|id| id.0.to_vec());
    let status_code = span.status.as_ref().map_or(0, |s| s.code);
    tx.prepare_cached(
        "INSERT INTO spans (trace_id, span_id, parent_span_id, seq, resource_id, name, kind,
                            start_unix_nanos, end_unix_nanos, status_code, span, workspace)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT (trace_id, span_id) DO NOTHING",
    )?
    .execute(params![
        item.trace_id.0.as_slice(),
        item.span_id.0.as_slice(),
        parent,
        seq as i64,
        resource_id,
        span.name,
        span.kind,
        span.start_time_unix_nano as i64,
        span.end_time_unix_nano as i64,
        status_code,
        span.encode_to_vec(),
        workspace,
    ])?;
    cache_calls::record(tx, item, seq, workspace)?;
    Ok(())
}

fn insert_payload_event(
    tx: &Transaction<'_>,
    item: &LogItem,
    resource_id: i64,
    seq: u64,
) -> Result<(), TraceStoreError> {
    let r = &item.record;
    let time = if r.time_unix_nano != 0 {
        r.time_unix_nano
    } else {
        r.observed_time_unix_nano
    };
    tx.prepare_cached(
        "INSERT INTO payload_events (trace_id, span_id, seq, resource_id, time_unix_nanos, record)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![
        item.trace_id.map(|id| id.0.to_vec()),
        item.span_id.map(|id| id.0.to_vec()),
        seq as i64,
        resource_id,
        time as i64,
        r.encode_to_vec(),
    ])?;
    Ok(())
}

/// Recomputes `trace_id`'s summary from its spans; deletes it when none remain.
///
/// The service of the span that handled the root's request names the trace
/// (see [`trace_spans`]), and the workspace it came from is the trace's. The
/// route is that span's `http.route`, else the root's. The trace failed when
/// a span did (see [`failed`]).
fn refresh_summary(tx: &Transaction<'_>, trace_id: &TraceId) -> Result<(), TraceStoreError> {
    let id = trace_id.0.as_slice();
    tx.execute(
        "DELETE FROM trace_summaries WHERE trace_id = ?1",
        params![id],
    )?;
    let Some(spans) = trace_spans(tx, id)? else {
        return Ok(());
    };
    let TraceSpans {
        root,
        name,
        workspace,
        service,
        handler,
        call,
    } = spans;
    let mut route = span_route(tx, id, &handler)?;
    if route.is_empty() && handler != root {
        route = span_route(tx, id, &root)?;
    }
    let status_code = span_status_code(tx, id, &root)?;
    let is_error = failed(tx, id)?;
    tx.prepare_cached(
        "INSERT INTO trace_summaries
             (trace_id, service_name, root_name, started_at_unix_nanos, duration_nanos,
              is_error, span_count, workspace, route, status_code,
              root_span_id, handler_span_id, call_span_id)
         SELECT ?1, ?3, ?4, MIN(s.start_unix_nanos),
                MAX(s.end_unix_nanos) - MIN(s.start_unix_nanos),
                ?2, COUNT(*), ?5, ?6, ?7, ?8, NULLIF(?9, ?8), ?10
         FROM spans s
         WHERE s.trace_id = ?1",
    )?
    .execute(params![
        id,
        is_error,
        service,
        name,
        workspace,
        route,
        status_code,
        root,
        handler,
        call,
    ])?;
    Ok(())
}

/// The spans a trace's summary is read from.
struct TraceSpans {
    /// Its root: the earliest span whose parent is not in the trace, or, for
    /// a workspace call's span, its earliest child.
    root: Vec<u8>,
    /// The reported root span's name and service, and the trace's workspace.
    name: String,
    workspace: String,
    service: String,
    /// The span that handled the root's request: a gateway's handler (see
    /// [`handling_span`]), else the root.
    handler: Vec<u8>,
    /// The call's span, when the daemon made the request.
    call: Option<Vec<u8>>,
}

/// The spans `trace_id`'s summary is read from; `None` when it has none.
fn trace_spans(conn: &Connection, id: &[u8]) -> Result<Option<TraceSpans>, TraceStoreError> {
    let columns = |row: &rusqlite::Row<'_>| {
        Ok((
            row.get::<_, Vec<u8>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Vec<u8>>(2)?,
            row.get::<_, String>(3)?,
        ))
    };
    let root = conn
        .prepare_cached(
            "SELECT s.span, s.workspace, r.scope, r.service_name
             FROM spans s JOIN resources r ON r.id = s.resource_id
             WHERE s.trace_id = ?1
             ORDER BY EXISTS (
                          SELECT 1 FROM spans p
                          WHERE p.trace_id = s.trace_id AND p.span_id = s.parent_span_id
                      ),
                      s.start_unix_nanos, s.span_id
             LIMIT 1",
        )?
        .query_row(params![id], columns)
        .optional()?;
    let Some((span, mut workspace, scope, service)) = root else {
        return Ok(None);
    };
    let mut root = Span::decode(span.as_slice())?;
    let name = root.name.clone();
    let mut scope = scope_name(&scope)?;
    // Read request details from the earliest child of a workspace call.
    let mut call = None;
    if is_call(&scope, &root) {
        let child = conn
            .query_row(
                "SELECT s.span, s.workspace, r.scope, r.service_name
                 FROM spans s JOIN resources r ON r.id = s.resource_id
                 WHERE s.trace_id = ?1 AND s.parent_span_id = ?2
                 ORDER BY s.start_unix_nanos
                 LIMIT 1",
                params![id, root.span_id],
                columns,
            )
            .optional()?;
        call = Some(root.span_id.clone());
        if let Some((span, child_workspace, child_scope, _)) = child {
            root = Span::decode(span.as_slice())?;
            workspace = child_workspace;
            scope = scope_name(&child_scope)?;
        }
    }
    let handler = if is_gateway(&scope, &root) {
        trace_handler(conn, id, &root.span_id)?
    } else {
        root.span_id.clone()
    };
    Ok(Some(TraceSpans {
        root: root.span_id,
        name,
        workspace,
        service,
        handler,
        call,
    }))
}

/// Fills in what `row`'s root handled and how its request came in, as its
/// spans' attributes say (see [`RequestOf`]): read when listed, not stored.
fn read_request(conn: &Connection, row: &mut TraceSummaryRow) -> Result<(), TraceStoreError> {
    let id = row.trace_id.0.as_slice();
    // The summary already resolved the request through any gateway hops.
    let mut stmt = conn.prepare_cached(
        "SELECT r.span, h.span, c.span
         FROM trace_summaries t
         JOIN spans r ON r.trace_id = t.trace_id AND r.span_id = t.root_span_id
         LEFT JOIN spans h ON h.trace_id = t.trace_id AND h.span_id = t.handler_span_id
         LEFT JOIN spans c ON c.trace_id = t.trace_id AND c.span_id = t.call_span_id
         WHERE t.trace_id = ?1",
    )?;
    let mut rows = stmt.query([id])?;
    let (root, handler, call) = if let Some(spans) = rows.next()? {
        let optional = |index| -> Result<_, TraceStoreError> {
            let bytes = spans
                .get_ref(index)?
                .as_blob_or_null()
                .map_err(rusqlite::Error::from)?;
            Ok(bytes.map(Span::decode).transpose()?.map(|s| s.attributes))
        };
        let root = spans.get_ref(0)?.as_blob().map_err(rusqlite::Error::from)?;
        (
            Span::decode(root)?.attributes,
            optional(1)?.unwrap_or_default(),
            optional(2)?,
        )
    } else {
        // Summaries written before migration 15 lack the span IDs.
        let Some(spans) = trace_spans(conn, id)? else {
            return Ok(());
        };
        let root = span_attributes(conn, id, &spans.root)?;
        let handler = if spans.handler == spans.root {
            Vec::new()
        } else {
            span_attributes(conn, id, &spans.handler)?
        };
        let call = match &spans.call {
            Some(call) => Some(span_attributes(conn, id, call)?),
            None => None,
        };
        (root, handler, call)
    };
    let request = RequestOf::new(&handler, &root);
    row.kind = request.kind();
    row.method = request.root_text(semattr::HTTP_REQUEST_METHOD).to_string();
    row.path = request.text(semattr::URL_PATH).to_string();
    row.grpc_status_code = request.int(semattr::ENCORE_GRPC_STATUS_CODE);
    row.graphql = request.graphql();
    row.gateway = request.root_text(semattr::ENCORE_GATEWAY_NAME).to_string();
    row.caller = request.caller(call.as_deref());
    Ok(())
}

/// What a trace's root handled, as the attributes of the span that handled
/// its request and of the root say: each read from the handling span, else
/// the root.
struct RequestOf<'a> {
    handler: &'a [KeyValue],
    root: &'a [KeyValue],
}

impl<'a> RequestOf<'a> {
    fn new(handler: &'a [KeyValue], root: &'a [KeyValue]) -> Self {
        RequestOf { handler, root }
    }

    fn value(&self, key: &str) -> Option<&'a any_value::Value> {
        attribute(self.handler, key).or_else(|| attribute(self.root, key))
    }

    /// The text attribute `key`; empty without one.
    fn text(&self, key: &str) -> &'a str {
        match self.value(key) {
            Some(any_value::Value::StringValue(s)) => s,
            _ => "",
        }
    }

    /// The root's text attribute `key`; empty without one.
    fn root_text(&self, key: &str) -> &'a str {
        match attribute(self.root, key) {
            Some(any_value::Value::StringValue(s)) => s,
            _ => "",
        }
    }

    /// The integer attribute `key`, if a non-negative one.
    fn int(&self, key: &str) -> Option<u32> {
        match self.value(key)? {
            any_value::Value::IntValue(n) => u32::try_from(*n).ok(),
            any_value::Value::StringValue(n) => n.parse().ok(),
            _ => None,
        }
    }

    /// What it was: the protocol its endpoint speaks, a Pub/Sub delivery
    /// when the root is one, else an HTTP request when the root has a
    /// method.
    fn kind(&self) -> TraceKind {
        match self.text(semattr::ENCORE_REQUEST_PROTOCOL) {
            "grpc" => return TraceKind::Grpc,
            "graphql" => return TraceKind::Graphql,
            _ => {}
        }
        if attribute(self.root, semattr::ENCORE_PUBSUB_SUBSCRIPTION).is_some() {
            TraceKind::Pubsub
        } else if !self.root_text(semattr::HTTP_REQUEST_METHOD).is_empty() {
            TraceKind::Http
        } else {
            TraceKind::Unspecified
        }
    }

    /// Who made the request: the client a call's span (`call`) names when
    /// the daemon made it, else someone outside; `None` when the trace is no
    /// request, as a startup's or a Pub/Sub delivery's.
    fn caller(&self, call: Option<&[KeyValue]>) -> Option<TraceCaller> {
        if matches!(self.kind(), TraceKind::Unspecified | TraceKind::Pubsub) {
            return None;
        }
        let user_agent = self.text(semattr::USER_AGENT_ORIGINAL).to_string();
        let Some(call) = call else {
            return Some(TraceCaller {
                kind: CallerKind::External,
                name: String::new(),
                user_agent,
            });
        };
        let text = |key| match attribute(call, key) {
            Some(any_value::Value::StringValue(s)) => s.as_str(),
            _ => "",
        };
        use semval::encore_call_client_kind as kind;
        Some(TraceCaller {
            kind: match text(semattr::ENCORE_CALL_CLIENT_KIND) {
                kind::DASHBOARD => CallerKind::Dashboard,
                kind::MCP => CallerKind::Mcp,
                // A call from before calls said who made them, or from a
                // client of the daemon's API.
                _ => CallerKind::Cli,
            },
            name: text(semattr::ENCORE_CALL_CLIENT_NAME).to_string(),
            user_agent,
        })
    }

    /// A GraphQL request's operation; `None` but for one.
    fn graphql(&self) -> Option<GraphqlOperation> {
        (self.kind() == TraceKind::Graphql).then(|| GraphqlOperation {
            operation_type: self
                .text(semattr::ENCORE_GRAPHQL_OPERATION_TYPE)
                .to_string(),
            name: self
                .text(semattr::ENCORE_GRAPHQL_OPERATION_NAME)
                .to_string(),
            error_count: self.int(semattr::ENCORE_GRAPHQL_ERROR_COUNT),
        })
    }
}

/// The value of the attribute `key` among `attrs`.
fn attribute<'a>(attrs: &'a [KeyValue], key: &str) -> Option<&'a any_value::Value> {
    attrs
        .iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value.as_ref()?.value.as_ref())
}

/// The attributes of `trace_id`'s span `span_id`.
fn span_attributes(
    conn: &Connection,
    trace_id: &[u8],
    span_id: &[u8],
) -> Result<Vec<KeyValue>, TraceStoreError> {
    let span: Vec<u8> = conn.query_row(
        "SELECT span FROM spans WHERE trace_id = ?1 AND span_id = ?2",
        params![trace_id, span_id],
        |row| row.get(0),
    )?;
    Ok(Span::decode(span.as_slice())?.attributes)
}

/// The `http.route` of `trace_id`'s span `span_id`; empty without one.
fn span_route(
    tx: &Transaction<'_>,
    trace_id: &[u8],
    span_id: &[u8],
) -> Result<String, TraceStoreError> {
    let route = span_attribute(
        tx,
        trace_id,
        span_id,
        encore_telemetry::semconv::attr::HTTP_ROUTE,
    )?
    .and_then(|value| match value {
        any_value::Value::StringValue(route) => Some(route),
        _ => None,
    });
    Ok(route.unwrap_or_default())
}

/// The `http.response.status_code` of `trace_id`'s span `span_id`; 0
/// without one.
fn span_status_code(
    tx: &Transaction<'_>,
    trace_id: &[u8],
    span_id: &[u8],
) -> Result<u32, TraceStoreError> {
    let key = encore_telemetry::semconv::attr::HTTP_RESPONSE_STATUS_CODE;
    let code = span_attribute(tx, trace_id, span_id, key)?.and_then(|value| match value {
        any_value::Value::IntValue(code) => u32::try_from(code).ok(),
        any_value::Value::StringValue(code) => code.parse().ok(),
        _ => None,
    });
    Ok(code.unwrap_or_default())
}

/// The value of the attribute `key` of `trace_id`'s span `span_id`.
fn span_attribute(
    tx: &Transaction<'_>,
    trace_id: &[u8],
    span_id: &[u8],
    key: &str,
) -> Result<Option<any_value::Value>, TraceStoreError> {
    let span: Vec<u8> = tx.query_row(
        "SELECT span FROM spans WHERE trace_id = ?1 AND span_id = ?2",
        params![trace_id, span_id],
        |row| row.get(0),
    )?;
    Ok(Span::decode(span.as_slice())?
        .attributes
        .into_iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value?.value))
}

/// Whether a span failed, excluding gateway upstream requests and workspace
/// calls with a child span. A 4xx fails the `CLIENT` span but not the `SERVER`.
fn failed(tx: &Transaction<'_>, trace_id: &[u8]) -> Result<bool, TraceStoreError> {
    let mut stmt = tx.prepare_cached(
        "SELECT s.span, r.scope,
                EXISTS (SELECT 1 FROM spans c
                        WHERE c.trace_id = s.trace_id AND c.parent_span_id = s.span_id)
         FROM spans s JOIN resources r ON r.id = s.resource_id
         WHERE s.trace_id = ?1 AND s.status_code = ?2",
    )?;
    let mut rows = stmt.query(params![trace_id, status::StatusCode::Error as i32])?;
    while let Some(row) = rows.next()? {
        let span: Vec<u8> = row.get(0)?;
        let scope: Vec<u8> = row.get(1)?;
        let answered: bool = row.get(2)?;
        let span = Span::decode(span.as_slice())?;
        let scope = scope_name(&scope)?;
        if span.kind != SpanKind::Client as i32
            || !(is_gateway(&scope, &span) || (answered && is_call(&scope, &span)))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The id of the span that handled the request of `trace_id`'s
/// span `root_id` (see [`handling_span`]).
fn trace_handler(
    conn: &Connection,
    trace_id: &[u8],
    root_id: &[u8],
) -> Result<Vec<u8>, TraceStoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT s.span, r.scope
         FROM spans s JOIN resources r ON r.id = s.resource_id
         WHERE s.trace_id = ?1",
    )?;
    let mut rows = stmt.query(params![trace_id])?;
    let mut scopes = HashMap::new();
    let mut spans = Vec::new();
    while let Some(row) = rows.next()? {
        let span: Vec<u8> = row.get(0)?;
        let scope: Vec<u8> = row.get(1)?;
        let scope = match scopes.entry(scope) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let name = scope_name(entry.key())?;
                entry.insert(name)
            }
        };
        let span = Span::decode(span.as_slice())?;
        let gateway = is_gateway(scope, &span);
        spans.push(ServiceSpan {
            span_id: span.span_id,
            parent_span_id: span.parent_span_id,
            start: span.start_time_unix_nano,
            server: span.kind == SpanKind::Server as i32,
            gateway,
        });
    }
    let root = spans
        .iter()
        .position(|s| s.span_id == root_id)
        .expect("the root is one of the trace's spans");
    Ok(spans[handling_span(&spans, root)].span_id.clone())
}

/// The name of an encoded `ScopeSpans`' instrumentation scope.
fn scope_name(scope: &[u8]) -> Result<String, TraceStoreError> {
    Ok(ScopeSpans::decode(scope)?
        .scope
        .map(|s| s.name)
        .unwrap_or_default())
}

/// A span, as [`handling_span`] reads it.
struct ServiceSpan {
    span_id: Vec<u8>,
    parent_span_id: Vec<u8>,
    start: u64,
    server: bool,
    gateway: bool,
}

/// Workspace calls share the runtime scope with hops but carry caller attributes.
fn is_call(scope: &str, span: &Span) -> bool {
    span.kind == SpanKind::Client as i32
        && (scope == LEGACY_CALL_SCOPE
            || (scope == scope::RUNTIME
                && attribute(&span.attributes, semattr::ENCORE_CALL_CLIENT_KIND).is_some()))
}

/// Identifies gateway HTTP spans for request details and status.
fn is_gateway(scope: &str, span: &Span) -> bool {
    matches!(span.kind(), SpanKind::Server | SpanKind::Client)
        && (scope::is_gateway_hop(scope)
            || (scope == scope::RUNTIME
                && attribute(&span.attributes, semattr::HTTP_REQUEST_METHOD).is_some()
                && attribute(&span.attributes, semattr::ENCORE_PUBSUB_SUBSCRIPTION).is_none()
                && !is_call(scope, span)))
}

/// The nearest non-hop `SERVER` below the root hop. Without one, use the
/// nearest hop `SERVER` for request details.
fn handling_span(spans: &[ServiceSpan], root: usize) -> usize {
    let mut hop = None;
    let mut children: HashMap<&[u8], Vec<usize>> = HashMap::new();
    for (i, span) in spans.iter().enumerate() {
        children.entry(&span.parent_span_id).or_default().push(i);
    }
    let mut seen = HashSet::from([root]);
    let mut level = vec![root];
    while !level.is_empty() {
        let mut next: Vec<usize> = level
            .iter()
            .flat_map(|&i| {
                children
                    .get(spans[i].span_id.as_slice())
                    .into_iter()
                    .flatten()
            })
            .copied()
            .filter(|&i| seen.insert(i))
            .collect();
        next.sort_by_key(|&i| spans[i].start);
        if let Some(&handler) = next.iter().find(|&&i| spans[i].server && !spans[i].gateway) {
            return handler;
        }
        if hop.is_none() {
            hop = next.iter().copied().find(|&i| spans[i].server);
        }
        level = next;
    }
    hop.unwrap_or(root)
}

/// Applies the embedded schema migrations.
async fn migrate(conn: Arc<Mutex<Connection>>) -> Result<(), MigrateError> {
    let source = EmbeddedSource::new([
        EmbeddedMigration {
            version: 1,
            identifier: "trace_schema".to_string(),
            up: include_str!("migrations/1_trace_schema.up.sql").to_string(),
            down: Some(include_str!("migrations/1_trace_schema.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 2,
            identifier: "otlp_schema".to_string(),
            up: include_str!("migrations/2_otlp_schema.up.sql").to_string(),
            down: Some(include_str!("migrations/2_otlp_schema.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 3,
            identifier: "logs".to_string(),
            up: include_str!("migrations/3_logs.up.sql").to_string(),
            down: Some(include_str!("migrations/3_logs.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 4,
            identifier: "traces_by_workspace".to_string(),
            up: include_str!("migrations/4_traces_by_workspace.up.sql").to_string(),
            down: Some(include_str!("migrations/4_traces_by_workspace.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 5,
            identifier: "payload_events".to_string(),
            up: include_str!("migrations/5_payload_events.up.sql").to_string(),
            down: Some(include_str!("migrations/5_payload_events.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 6,
            identifier: "finished_spans_only".to_string(),
            up: include_str!("migrations/6_finished_spans_only.up.sql").to_string(),
            down: Some(include_str!("migrations/6_finished_spans_only.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 7,
            identifier: "trace_routes".to_string(),
            up: include_str!("migrations/7_trace_routes.up.sql").to_string(),
            down: Some(include_str!("migrations/7_trace_routes.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 8,
            identifier: "cache_calls".to_string(),
            up: include_str!("migrations/8_cache_calls.up.sql").to_string(),
            down: Some(include_str!("migrations/8_cache_calls.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 9,
            identifier: "cache_call_keys".to_string(),
            up: include_str!("migrations/9_cache_call_keys.up.sql").to_string(),
            down: Some(include_str!("migrations/9_cache_call_keys.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 10,
            identifier: "metrics".to_string(),
            up: include_str!("migrations/10_metrics.up.sql").to_string(),
            down: Some(include_str!("migrations/10_metrics.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 11,
            identifier: "metric_series".to_string(),
            up: include_str!("migrations/11_metric_series.up.sql").to_string(),
            down: Some(include_str!("migrations/11_metric_series.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 12,
            identifier: "cache_call_database".to_string(),
            up: include_str!("migrations/12_cache_call_database.up.sql").to_string(),
            down: Some(include_str!("migrations/12_cache_call_database.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 13,
            identifier: "log_scopes".to_string(),
            up: include_str!("migrations/13_log_scopes.up.sql").to_string(),
            down: Some(include_str!("migrations/13_log_scopes.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 14,
            identifier: "trace_status_codes".to_string(),
            up: include_str!("migrations/14_trace_status_codes.up.sql").to_string(),
            down: Some(include_str!("migrations/14_trace_status_codes.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 15,
            identifier: "request_spans".to_string(),
            up: include_str!("migrations/15_request_spans.up.sql").to_string(),
            down: Some(include_str!("migrations/15_request_spans.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 16,
            identifier: "cache_calls_by_workspace".to_string(),
            up: include_str!("migrations/16_cache_calls_by_workspace.up.sql").to_string(),
            down: Some(include_str!("migrations/16_cache_calls_by_workspace.down.sql").to_string()),
        },
    ])
    .map_err(MigrateError::from)?;
    let driver = SqliteDriver::new(
        conn,
        SqliteOptions {
            table: VERSION_TABLE.to_string(),
        },
    );
    let migrator = Migrator::new(Box::new(source), Box::new(driver)).with_mode(Mode::Atomic);
    match migrator.up().await {
        Ok(()) | Err(MigrateError::NoChange) => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_telemetry::otlp::trace::v1::Status;

    fn origin(service: &str) -> Arc<Origin> {
        Arc::new(Origin::new(
            Some(Resource {
                attributes: vec![KeyValue {
                    key: "service.name".into(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue(service.into())),
                    }),
                }],
                ..Default::default()
            }),
            String::new(),
            None,
            String::new(),
        ))
    }

    struct S {
        trace: u8,
        span: u8,
        parent: u8,
        start: u64,
        end: u64,
        error: bool,
        name: &'static str,
        kind: SpanKind,
        /// Its `http.route`.
        route: Option<&'static str>,
    }

    impl Default for S {
        fn default() -> Self {
            S {
                trace: 1,
                span: 1,
                parent: 0,
                start: 100,
                end: 200,
                error: false,
                name: "root",
                kind: SpanKind::Internal,
                route: None,
            }
        }
    }

    fn item(origin: &Arc<Origin>, s: S) -> Item {
        let span = Span {
            trace_id: vec![s.trace; 16],
            span_id: vec![s.span; 8],
            parent_span_id: if s.parent == 0 {
                Vec::new()
            } else {
                vec![s.parent; 8]
            },
            name: s.name.into(),
            kind: s.kind as i32,
            start_time_unix_nano: s.start,
            end_time_unix_nano: s.end,
            status: s.error.then(|| Status {
                code: status::StatusCode::Error as i32,
                message: String::new(),
            }),
            attributes: [(encore_telemetry::semconv::attr::HTTP_ROUTE, s.route)]
                .into_iter()
                .filter_map(|(key, value)| {
                    Some(KeyValue {
                        key: key.into(),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue(value?.into())),
                        }),
                    })
                })
                .collect(),
            ..Default::default()
        };
        Item::Span(SpanItem::new(origin.clone(), span).expect("valid ids"))
    }

    fn spans(trace: &StoredTrace) -> Vec<&Span> {
        trace
            .resource_spans
            .iter()
            .flat_map(|rs| &rs.scope_spans)
            .flat_map(|ss| &ss.spans)
            .collect()
    }

    fn get(store: &TraceStore, trace: u8) -> Option<StoredTrace> {
        store.get_trace(&TraceId([trace; 16])).unwrap()
    }

    #[tokio::test]
    async fn roundtrip() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        store
            .insert(&[
                item(&users, S::default()),
                item(
                    &users,
                    S {
                        span: 2,
                        parent: 1,
                        start: 150,
                        end: 300,
                        error: true,
                        name: "child",
                        ..S::default()
                    },
                ),
                item(
                    &users,
                    S {
                        trace: 2,
                        start: 1_000,
                        end: 1_050,
                        ..S::default()
                    },
                ),
            ])
            .unwrap();

        let traces = store.list_traces(&TraceQuery::default()).unwrap().traces;
        assert_eq!(traces.len(), 2);
        assert_eq!(traces[0].trace_id, TraceId([2; 16]));
        assert_eq!(
            traces[1],
            TraceSummaryRow {
                trace_id: TraceId([1; 16]),
                service_name: "users".into(),
                root_name: "root".into(),
                started_at_unix_nanos: 100,
                duration_nanos: 200,
                is_error: true,
                span_count: 2,
                log_count: 0,
                payload_count: 0,
                status_code: 0,
                route: String::new(),
                kind: TraceKind::Unspecified,
                method: String::new(),
                path: String::new(),
                grpc_status_code: None,
                graphql: None,
                gateway: String::new(),
                caller: None,
            }
        );

        let trace = get(&store, 1).unwrap();
        assert_eq!(trace.resource_spans.len(), 1);
        assert_eq!(trace.resource_spans[0].resource, users.resource);
        let names: Vec<_> = spans(&trace).iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["root", "child"]);
        assert!(get(&store, 9).is_none());
    }

    #[tokio::test]
    async fn a_trace_lists_the_reported_root_service() {
        let store = TraceStore::in_memory().await.unwrap();
        let scoped = |service: &str, scope: &str| {
            let mut origin = Arc::unwrap_or_clone(origin(service));
            origin.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
                name: scope.into(),
                ..Default::default()
            });
            Arc::new(origin)
        };
        let gateway = scoped("api", encore_telemetry::scope::GATEWAY_EDGE);
        // A hop handing requests to billing, or to orders.
        let call = scoped("billing", encore_telemetry::scope::PLATFORM_GATEWAY);
        let to_orders = scoped("orders", scope::GATEWAY_LEGACY);
        let (users, billing) = (origin("users"), origin("billing"));
        let server = |trace, span, parent| S {
            trace,
            span,
            parent,
            kind: SpanKind::Server,
            ..S::default()
        };
        let client = |trace, span, parent| S {
            kind: SpanKind::Client,
            ..server(trace, span, parent)
        };
        let service = |trace: u8| {
            let rows = store.list_traces(&TraceQuery::default()).unwrap().traces;
            let row = rows.iter().find(|r| r.trace_id == TraceId([trace; 16]));
            row.unwrap().service_name.clone()
        };

        store
            .insert(&[
                item(&gateway, server(1, 1, 0)),
                // The service never answered.
                item(&gateway, server(2, 1, 0)),
                // Through a call's span, below a span that is no server.
                item(&gateway, server(3, 1, 0)),
                item(
                    &users,
                    S {
                        trace: 3,
                        span: 2,
                        parent: 1,
                        ..S::default()
                    },
                ),
                item(&call, server(3, 3, 2)),
                item(&billing, server(3, 4, 3)),
                // Not the gateway's.
                item(&users, server(4, 1, 0)),
                // Through the gateway's span of its upstream request.
                item(&gateway, server(5, 1, 0)),
                item(&gateway, client(5, 2, 1)),
                item(&users, server(5, 3, 2)),
                // Sent upstream, never answered.
                item(&gateway, server(6, 1, 0)),
                item(&gateway, client(6, 2, 1)),
                // A call the run proxy sent upstream, answered.
                item(&call, server(7, 1, 0)),
                item(&call, client(7, 2, 1)),
                item(&billing, server(7, 3, 2)),
                // A call the run proxy sent upstream, never answered.
                item(&call, server(8, 1, 0)),
                item(&call, client(8, 2, 1)),
                // Sent on to a hop handing it to a service that records no
                // span.
                item(&gateway, server(9, 1, 0)),
                item(&gateway, client(9, 2, 1)),
                item(&to_orders, server(9, 3, 2)),
                item(&to_orders, client(9, 4, 3)),
                item(&to_orders, server(10, 1, 0)),
                item(&to_orders, client(10, 2, 1)),
            ])
            .unwrap();
        assert_eq!(service(1), "api");
        assert_eq!(service(2), "api");
        assert_eq!(service(3), "api");
        assert_eq!(service(4), "users");
        assert_eq!(service(5), "api");
        assert_eq!(service(6), "api");
        assert_eq!(service(7), "billing");
        assert_eq!(service(8), "billing");
        assert_eq!(service(9), "api");
        assert_eq!(service(10), "orders");

        // The handling span arrives after its root.
        store.insert(&[item(&users, server(1, 2, 1))]).unwrap();
        assert_eq!(service(1), "api");
    }

    #[tokio::test]
    async fn runtime_http_hops_do_not_rename_the_trace() {
        let store = TraceStore::in_memory().await.unwrap();
        let scoped = |service: &str, scope: &str| {
            let mut origin = Arc::unwrap_or_clone(origin(service));
            origin.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
                name: scope.into(),
                ..Default::default()
            });
            Arc::new(origin)
        };
        let daemon = scoped("encore.daemon", scope::RUNTIME);
        let server = |span, parent| S {
            span,
            parent,
            kind: SpanKind::Server,
            ..S::default()
        };
        let client = |span, parent| S {
            kind: SpanKind::Client,
            ..server(span, parent)
        };
        let row = || {
            store
                .list_traces(&TraceQuery::default())
                .unwrap()
                .traces
                .remove(0)
        };
        store
            .insert(&[
                runtime_http(item(&daemon, server(1, 0))),
                runtime_http(item(&daemon, client(2, 1))),
                runtime_http(item(
                    &daemon,
                    S {
                        route: Some("/charge"),
                        ..server(3, 2)
                    },
                )),
                runtime_http(with_attrs(
                    item(
                        &daemon,
                        S {
                            error: true,
                            ..client(4, 3)
                        },
                    ),
                    &[(semattr::ENCORE_TARGET_SERVICE_NAME, Ok("billing"))],
                )),
            ])
            .unwrap();
        let fallback = row();
        assert_eq!(fallback.service_name, "encore.daemon");
        assert_eq!(fallback.route, "/charge");
        assert!(
            !fallback.is_error,
            "a hop's failed CLIENT span is not a trace failure"
        );

        // Unmarked runtime spans include historical SDK handlers.
        let handler = scoped("billing-worker", scope::RUNTIME);
        store.insert(&[item(&handler, server(5, 4))]).unwrap();
        assert_eq!(row().service_name, "encore.daemon");
        // An ordinary runtime CLIENT is not a hop, even with a logical target.
        store
            .insert(&[with_attrs(
                item(
                    &handler,
                    S {
                        error: true,
                        ..client(6, 5)
                    },
                ),
                &[(semattr::ENCORE_TARGET_SERVICE_NAME, Ok("payments"))],
            )])
            .unwrap();
        assert!(row().is_error);
    }

    fn runtime_http(item: Item) -> Item {
        with_attrs(item, &[(semattr::HTTP_REQUEST_METHOD, Ok("POST"))])
    }

    #[tokio::test]
    async fn a_calls_trace_lists_the_reported_call_span() {
        let store = TraceStore::in_memory().await.unwrap();
        let scoped = |service: &str, scope: &str| {
            let mut origin = Arc::unwrap_or_clone(origin(service));
            origin.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
                name: scope.into(),
                ..Default::default()
            });
            Arc::new(origin)
        };
        let call = scoped("encore-daemon", LEGACY_CALL_SCOPE);
        let gateway = scoped("api", scope::GATEWAY_LEGACY);
        let span = |trace, span, parent, kind, name| S {
            trace,
            span,
            parent,
            kind,
            name,
            ..S::default()
        };
        store
            .insert(&[
                item(&call, span(1, 1, 0, SpanKind::Client, "call GET /users")),
                item(&gateway, span(1, 2, 1, SpanKind::Server, "GET /users")),
                item(
                    &origin("users"),
                    span(1, 3, 2, SpanKind::Server, "users.list"),
                ),
                // Nothing under it yet.
                item(&call, span(2, 1, 0, SpanKind::Client, "call GET /users")),
            ])
            .unwrap();
        let rows = store.list_traces(&TraceQuery::default()).unwrap().traces;
        let row = |trace: u8| {
            rows.iter()
                .find(|r| r.trace_id == TraceId([trace; 16]))
                .unwrap()
        };
        assert_eq!(row(1).root_name, "call GET /users");
        assert_eq!(row(1).service_name, "encore-daemon");
        assert_eq!(row(1).span_count, 3);
        assert_eq!(row(2).root_name, "call GET /users");
    }

    #[tokio::test]
    async fn a_gateways_failed_upstream_request_alone_fails_no_trace() {
        let store = TraceStore::in_memory().await.unwrap();
        let mut gateway = Arc::unwrap_or_clone(origin("api"));
        gateway.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
            name: scope::GATEWAY_LEGACY.into(),
            ..Default::default()
        });
        let mut proxy = Arc::unwrap_or_clone(origin("users"));
        proxy.scope = gateway.scope.clone();
        let (gateway, proxy, users) = (Arc::new(gateway), Arc::new(proxy), origin("users"));
        let span = |trace, span, parent, kind, error| S {
            trace,
            span,
            parent,
            kind,
            error,
            ..S::default()
        };
        let failed = |trace: u8| {
            let rows = store.list_traces(&TraceQuery::default()).unwrap().traces;
            let row = rows.iter().find(|r| r.trace_id == TraceId([trace; 16]));
            row.unwrap().is_error
        };
        store
            .insert(&[
                // The service answered 404.
                item(&gateway, span(1, 1, 0, SpanKind::Server, false)),
                item(&gateway, span(1, 2, 1, SpanKind::Client, true)),
                item(&users, span(1, 3, 2, SpanKind::Server, false)),
                // The gateway could not connect, and answered 502.
                item(&gateway, span(2, 1, 0, SpanKind::Server, true)),
                item(&gateway, span(2, 2, 1, SpanKind::Client, true)),
                // A call the run proxy sent, answered 404.
                item(&proxy, span(3, 1, 0, SpanKind::Server, false)),
                item(&proxy, span(3, 2, 1, SpanKind::Client, true)),
                item(&users, span(3, 3, 2, SpanKind::Server, false)),
            ])
            .unwrap();
        assert!(!failed(1));
        assert!(failed(2));
        assert!(!failed(3));
    }

    #[tokio::test]
    async fn a_calls_failed_request_alone_fails_no_trace_once_answered() {
        let store = TraceStore::in_memory().await.unwrap();
        let scoped = |service: &str, scope: &str| {
            let mut origin = Arc::unwrap_or_clone(origin(service));
            origin.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
                name: scope.into(),
                ..Default::default()
            });
            Arc::new(origin)
        };
        let call = scoped("encore.daemon", scope::RUNTIME);
        let gateway = scoped("api", scope::GATEWAY_LEGACY);
        let users = origin("users");
        let call_span = |trace| {
            with_attrs(
                item(
                    &call,
                    S {
                        trace,
                        kind: SpanKind::Client,
                        error: true,
                        ..S::default()
                    },
                ),
                &[(semattr::ENCORE_CALL_CLIENT_KIND, Ok("dashboard"))],
            )
        };
        let span = |trace, span, parent, kind, error| S {
            trace,
            span,
            parent,
            kind,
            error,
            ..S::default()
        };
        let failed = |trace: u8| {
            let rows = store.list_traces(&TraceQuery::default()).unwrap().traces;
            let row = rows.iter().find(|r| r.trace_id == TraceId([trace; 16]));
            row.unwrap().is_error
        };
        store
            .insert(&[
                // The service answered 404.
                call_span(1),
                item(&gateway, span(1, 2, 1, SpanKind::Server, false)),
                item(&users, span(1, 3, 2, SpanKind::Server, false)),
                // The gateway could not reach the service, and answered 502.
                call_span(2),
                item(&gateway, span(2, 2, 1, SpanKind::Server, true)),
                // Nothing answered.
                call_span(3),
            ])
            .unwrap();
        assert!(!failed(1));
        assert!(failed(2));
        assert!(failed(3));
    }

    #[tokio::test]
    async fn a_span_stored_again_is_kept() {
        let store = TraceStore::in_memory().await.unwrap();
        let o = origin("users");
        store.insert(&[item(&o, S::default())]).unwrap();
        store
            .insert(&[item(
                &o,
                S {
                    end: 900,
                    ..S::default()
                },
            )])
            .unwrap();

        let trace = get(&store, 1).unwrap();
        assert_eq!(spans(&trace)[0].end_time_unix_nano, 200);
        assert_eq!(
            store.list_traces(&TraceQuery::default()).unwrap().traces[0].duration_nanos,
            100
        );
    }

    #[tokio::test]
    async fn gc_keeps_newest() {
        let store = TraceStore::in_memory().await.unwrap();
        let o = origin("users");
        let n = MAX_TRACES + 50;
        let items: Vec<Item> = (0..n)
            .map(|i| {
                let mut trace_id = vec![0xff; 16];
                trace_id[..8].copy_from_slice(&i.to_be_bytes());
                let span = Span {
                    trace_id,
                    span_id: vec![1; 8],
                    start_time_unix_nano: i + 1,
                    end_time_unix_nano: i + 2,
                    ..Default::default()
                };
                Item::Span(SpanItem::new(o.clone(), span).unwrap())
            })
            .collect();
        store.insert(&items).unwrap();
        store.gc().unwrap();

        assert_eq!(store.trace_count().unwrap(), MAX_TRACES);
        let traces = store
            .list_traces(&TraceQuery {
                limit: u32::MAX,
                ..Default::default()
            })
            .unwrap()
            .traces;
        assert_eq!(traces[0].started_at_unix_nanos, n);
        assert_eq!(traces.last().unwrap().started_at_unix_nanos, 51);
        let spans: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM spans", [], |r| r.get(0))
            .unwrap();
        assert_eq!(spans as u64, MAX_TRACES);
    }

    #[tokio::test]
    async fn resource_dedupe() {
        let store = TraceStore::in_memory().await.unwrap();
        store
            .insert(&[item(&origin("users"), S::default())])
            .unwrap();
        store
            .insert(&[
                item(
                    &origin("users"),
                    S {
                        trace: 2,
                        ..S::default()
                    },
                ),
                item(
                    &origin("orders"),
                    S {
                        trace: 3,
                        ..S::default()
                    },
                ),
            ])
            .unwrap();
        let resources: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM resources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(resources, 2);
    }

    #[tokio::test]
    async fn checkouts_sharing_a_store_list_and_clear_their_own() {
        let store = TraceStore::in_memory().await.unwrap();
        let orders = origin("orders");
        let trace = |n: u8| {
            item(
                &orders,
                S {
                    trace: n,
                    ..S::default()
                },
            )
        };
        store.insert_for("default", &[trace(1)]).unwrap();
        store.insert_for("feature", &[trace(2)]).unwrap();
        // Stored before traces were told apart by checkout.
        store.insert(&[trace(3)]).unwrap();
        let log = |workspace: &str| NewLog {
            workspace: workspace.into(),
            time_unix_nanos: 1,
            body: workspace.into(),
            ..Default::default()
        };
        store
            .append_logs(&[log("default"), log("feature")])
            .unwrap();

        let listed = |workspace: Option<&str>| {
            let mut ids: Vec<u8> = store
                .list_traces(&TraceQuery {
                    workspace,
                    ..Default::default()
                })
                .unwrap()
                .traces
                .iter()
                .map(|row| row.trace_id.0[0])
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(listed(Some("default")), [1, 3]);
        assert_eq!(listed(Some("feature")), [2, 3]);
        assert_eq!(listed(None), [1, 2, 3]);

        // Clearing one checkout's leaves the other's, and what is nobody's.
        store.clear("default").unwrap();
        assert_eq!(listed(None), [2, 3]);
        let logs = store.query_logs(&LogQuery::default()).unwrap();
        assert_eq!(
            logs.iter().map(|row| row.body.as_str()).collect::<Vec<_>>(),
            ["feature"]
        );
        // With what describes its spans.
        let kept = store.get_trace(&TraceId([2; 16])).unwrap().unwrap();
        assert_eq!(spans(&kept).len(), 1);
        assert!(store.get_trace(&TraceId([1; 16])).unwrap().is_none());
    }

    /// The first byte of each id `query` lists, and the cursor to the next page.
    fn page(store: &TraceStore, query: &TraceQuery<'_>) -> (Vec<u8>, Option<TraceCursor>) {
        let page = store.list_traces(query).unwrap();
        let ids = page.traces.iter().map(|row| row.trace_id.0[0]).collect();
        (ids, page.next)
    }

    #[tokio::test]
    async fn traces_are_filtered() {
        let store = TraceStore::in_memory().await.unwrap();
        // Gateway roots, which name their routes.
        let gateway = |name| {
            let mut origin = Arc::unwrap_or_clone(origin(name));
            origin.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
                name: scope::GATEWAY_LEGACY.into(),
                ..Default::default()
            });
            Arc::new(origin)
        };
        let (users, billing) = (gateway("users"), gateway("billing"));
        let trace = |origin: &Arc<Origin>, trace: u8, end: u64, error: bool, route| {
            item(
                origin,
                S {
                    trace,
                    start: trace as u64 * 1_000,
                    end: trace as u64 * 1_000 + end,
                    error,
                    kind: SpanKind::Server,
                    route,
                    ..S::default()
                },
            )
        };
        store
            .insert(&[
                trace(&users, 1, 10, false, Some("/users/{id}")),
                trace(&users, 2, 500, true, Some("/users/{id}")),
                trace(&users, 3, 500, false, Some("/users")),
                trace(&billing, 4, 10, true, Some("/charge")),
                trace(&billing, 5, 900, false, None),
            ])
            .unwrap();
        let listed = |filter: TraceFilter| {
            page(
                &store,
                &TraceQuery {
                    limit: 10,
                    filter,
                    ..Default::default()
                },
            )
            .0
        };

        assert_eq!(listed(TraceFilter::default()), [5, 4, 3, 2, 1]);
        let service = |s: &str| TraceFilter {
            service: Some(s.into()),
            ..Default::default()
        };
        assert_eq!(listed(service("users")), [3, 2, 1]);
        assert_eq!(listed(service("user")), [0u8; 0], "exact");
        let routes = |rs: &[&str]| TraceFilter {
            routes: rs.iter().map(|r| r.to_string()).collect(),
            ..Default::default()
        };
        assert_eq!(listed(routes(&["/users/{id}"])), [2, 1]);
        assert_eq!(listed(routes(&["/users"])), [3], "exact");
        assert_eq!(
            listed(routes(&["/users/{id}", "/users"])),
            [3, 2, 1],
            "any of"
        );
        let errors = TraceFilter {
            errors_only: true,
            ..Default::default()
        };
        assert_eq!(listed(errors.clone()), [4, 2]);
        let slow = TraceFilter {
            min_duration_nanos: Some(500),
            ..Default::default()
        };
        assert_eq!(listed(slow.clone()), [5, 3, 2], "at least");
        let longest = TraceFilter {
            min_duration_nanos: Some(u64::MAX),
            ..Default::default()
        };
        assert_eq!(listed(longest), [0u8; 0], "no trace took that long");
        let id = |s: &str| TraceFilter {
            trace_id: Some(s.into()),
            ..Default::default()
        };
        // Trace 4's id is 0x04 repeated.
        assert_eq!(listed(id("0404")), [4]);
        assert_eq!(listed(id("0A0b")), [0u8; 0]);
        assert_eq!(listed(id("05050505050505050505050505050505")), [5]);
        store
            .insert(&[trace(&users, 0x0a, 10, false, None)])
            .unwrap();
        assert_eq!(listed(id("0A0b")), [0u8; 0]);
        assert_eq!(listed(id("0A0a")), [0x0a], "whatever the case");

        // Together, every one holds.
        assert_eq!(
            listed(TraceFilter {
                errors_only: true,
                ..service("users")
            }),
            [2]
        );
        assert_eq!(
            listed(TraceFilter {
                min_duration_nanos: Some(500),
                ..routes(&["/users/{id}"])
            }),
            [2]
        );
        assert_eq!(
            listed(TraceFilter {
                errors_only: true,
                min_duration_nanos: Some(500),
                ..service("billing")
            }),
            [0u8; 0]
        );
    }

    #[tokio::test]
    async fn traces_are_filtered_by_their_spans_attributes() {
        let store = TraceStore::in_memory().await.unwrap();
        let (users, billing) = (origin("users"), origin("billing"));
        let mut edge = Arc::unwrap_or_clone(origin("users"));
        edge.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
            name: "edge".into(),
            attributes: vec![KeyValue {
                key: "tier".into(),
                value: Some(AnyValue {
                    value: Some(any_value::Value::StringValue("front".into())),
                }),
            }],
            ..Default::default()
        });
        let edge = Arc::new(edge);
        let span = |origin: &Arc<Origin>, trace: u8, span: u8, route| {
            item(
                origin,
                S {
                    trace,
                    span,
                    parent: if span == 1 { 0 } else { 1 },
                    start: trace as u64 * 1_000 + span as u64,
                    route: Some(route),
                    ..S::default()
                },
            )
        };
        store
            .insert(&[
                span(&edge, 1, 1, "/orders"),
                span(&billing, 1, 2, "/charge"),
                span(&users, 2, 1, "/users"),
                span(&billing, 3, 1, "/charge"),
            ])
            .unwrap();
        let attributes = |pairs: &[(&str, &str)]| TraceFilter {
            attributes: pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        };
        let listed = |filter: TraceFilter, limit, before| {
            page(
                &store,
                &TraceQuery {
                    limit,
                    filter,
                    before,
                    ..Default::default()
                },
            )
        };
        let route = attributes(&[("http.route", "/charge")]);
        assert_eq!(listed(route.clone(), 10, None), (vec![3, 1], None));
        // Each may be another span's, or another span's resource's.
        let both = attributes(&[("http.route", "/charge"), ("service.name", "users")]);
        assert_eq!(listed(both, 10, None).0, [1]);
        // A scope's.
        assert_eq!(listed(attributes(&[("tier", "front")]), 10, None).0, [1]);
        assert!(
            listed(attributes(&[("http.route", "/c")]), 10, None)
                .0
                .is_empty()
        );
        // A page at a time.
        let (first, next) = listed(route.clone(), 1, None);
        assert_eq!(first, [3]);
        assert_eq!(listed(route, 1, next).0, [1]);
    }

    #[tokio::test]
    async fn traces_are_filtered_by_their_lines_attributes() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        let span = |trace: u8| {
            item(
                &users,
                S {
                    trace,
                    start: trace as u64 * 1_000,
                    route: Some("/me"),
                    ..S::default()
                },
            )
        };
        store.insert(&[span(1), span(2)]).unwrap();
        let mut record = LogRecord::decode(line(1, 1_001, "signed in").record.as_slice()).unwrap();
        record.attributes.push(KeyValue {
            key: "user".into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue("alice".into())),
            }),
        });
        store
            .append_logs(&[NewLog {
                record: record.encode_to_vec(),
                ..line(1, 1_001, "signed in")
            }])
            .unwrap();
        let listed = |pairs: &[(&str, &str)]| {
            let filter = TraceFilter {
                attributes: pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                ..Default::default()
            };
            page(
                &store,
                &TraceQuery {
                    filter,
                    ..Default::default()
                },
            )
            .0
        };
        assert_eq!(listed(&[("user", "alice")]), [1]);
        // Listed as it is without the filter.
        let alice = TraceQuery {
            filter: TraceFilter {
                attributes: vec![("user".into(), "alice".into())],
                ..Default::default()
            },
            ..Default::default()
        };
        let filtered = store.list_traces(&alice).unwrap().traces;
        let all = store.list_traces(&TraceQuery::default()).unwrap().traces;
        assert_eq!(filtered[0].log_count, 1);
        assert_eq!(filtered[..], all[1..]);
        // One a line's, one a span's.
        assert_eq!(listed(&[("user", "alice"), ("http.route", "/me")]), [1]);
        assert!(listed(&[("user", "bob")]).is_empty());
    }

    #[tokio::test]
    async fn an_attribute_filter_counts_only_rows_through_the_last_match() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        let child = S {
            span: 2,
            parent: 1,
            ..S::default()
        };
        store
            .insert(&[item(&users, S::default()), item(&users, child)])
            .unwrap();
        store
            .append_logs(&[line(1, 101, "first"), line(1, 102, "second")])
            .unwrap();

        // Both spans have the same service, as do both lines. The order
        // within either query doesn't affect how many rows are needed.
        let conn = store.reader();
        let mut resources = HashMap::new();
        let mut scan = |services: &[&str]| {
            let wanted: Vec<_> = services
                .iter()
                .map(|s| ("service.name".into(), s.to_string()))
                .collect();
            trace_has(&conn, &TraceId([1; 16]), None, &wanted, &mut resources).unwrap()
        };
        assert_eq!(scan(&["users"]), (true, 1));
        assert_eq!(scan(&["users", "orders"]), (true, 3));
        assert_eq!(scan(&["missing"]), (false, 4));
    }

    #[tokio::test]
    async fn an_attribute_filter_reads_only_its_checkouts_spans_and_lines() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        let span = |span, parent, route| {
            item(
                &users,
                S {
                    span,
                    parent,
                    route: Some(route),
                    ..S::default()
                },
            )
        };
        store.insert_for("default", &[span(1, 0, "/me")]).unwrap();
        // The same trace, continued in another checkout.
        store
            .insert_for("feature", &[span(2, 1, "/charge")])
            .unwrap();
        store
            .append_logs(&[NewLog {
                workspace: "feature".into(),
                ..line(1, 1_001, "charged")
            }])
            .unwrap();
        let listed = |workspace, pairs: &[(&str, &str)]| {
            let filter = TraceFilter {
                attributes: pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                ..Default::default()
            };
            page(
                &store,
                &TraceQuery {
                    workspace,
                    filter,
                    ..Default::default()
                },
            )
            .0
        };
        assert_eq!(listed(Some("default"), &[("http.route", "/me")]), [1]);
        assert!(listed(Some("default"), &[("http.route", "/charge")]).is_empty());
        assert!(listed(Some("default"), &[("service.name", "orders")]).is_empty());
        assert_eq!(listed(None, &[("http.route", "/charge")]), [1]);
    }

    #[tokio::test]
    async fn an_attribute_filter_ends_a_page_where_it_stopped_reading() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        let mut items: Vec<Item> = (1..=10u8)
            .map(|trace| {
                item(
                    &users,
                    S {
                        trace,
                        start: trace as u64 * 1_000,
                        ..S::default()
                    },
                )
            })
            .collect();
        items.push(item(
            &users,
            S {
                trace: 11,
                start: 10,
                route: Some("/found"),
                ..S::default()
            },
        ));
        store.insert(&items).unwrap();
        let filter = TraceFilter {
            attributes: vec![("http.route".into(), "/found".into())],
            ..Default::default()
        };
        let mut before = None;
        let mut found = Vec::new();
        let mut pages = 0;
        loop {
            let (ids, next) = page(
                &store,
                &TraceQuery {
                    filter: filter.clone(),
                    before,
                    ..Default::default()
                },
            );
            pages += 1;
            found.extend(ids);
            match next {
                Some(next) => before = Some(next),
                None => break,
            }
        }
        assert_eq!(found, [11]);
        assert_eq!(pages, 2, "stopped after {MAX_SCANNED_SPANS} spans");
    }

    /// A listing reads no further back than it is told to: what is asked of
    /// one test's time is not asked of everything stored before it.
    #[tokio::test]
    async fn a_listing_since_a_time_leaves_out_what_started_before() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        let items: Vec<_> = (1..=4u8)
            .map(|trace| {
                item(
                    &users,
                    S {
                        trace,
                        start: trace as u64 * 1_000,
                        route: Some("/found"),
                        ..S::default()
                    },
                )
            })
            .collect();
        store.insert(&items).unwrap();
        let since = |since, attributes: Vec<(String, String)>| {
            let query = TraceQuery {
                filter: TraceFilter {
                    since_unix_nanos: Some(since),
                    attributes,
                    ..Default::default()
                },
                ..Default::default()
            };
            page(&store, &query)
        };
        // With and without attributes to look for, newest first.
        let route = || vec![("http.route".to_string(), "/found".to_string())];
        assert_eq!(since(3_000, Vec::new()), (vec![4, 3], None));
        assert_eq!(since(3_000, route()), (vec![4, 3], None));
        assert_eq!(since(4_001, route()), (vec![], None));
        assert_eq!(since(0, route()).0, [4, 3, 2, 1]);

        // A full attribute page leaves a cursor if another candidate
        // follows, even when that candidate is outside the window.
        let mut query = TraceQuery {
            limit: 2,
            filter: TraceFilter {
                attributes: route(),
                since_unix_nanos: Some(3_000),
                ..Default::default()
            },
            ..Default::default()
        };
        let (ids, next) = page(&store, &query);
        assert_eq!(ids, [4, 3]);
        query.before = Some(next.unwrap());
        assert_eq!(page(&store, &query), (vec![], None));

        // The first older trace ends the scan. Reading the summary beyond
        // it would fail on this invalid UTF-8 name.
        store
            .conn()
            .execute(
                "UPDATE trace_summaries SET root_name = CAST(x'ff' AS TEXT)
                 WHERE started_at_unix_nanos = 1000",
                [],
            )
            .unwrap();
        assert_eq!(since(3_000, Vec::new()), (vec![4, 3], None));
        assert_eq!(since(3_000, route()), (vec![4, 3], None));
    }

    #[tokio::test]
    async fn pages_follow_each_other_while_traces_arrive() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        let trace = |trace: u8, start: u64| {
            item(
                &users,
                S {
                    trace,
                    start,
                    end: start + 1,
                    ..S::default()
                },
            )
        };
        // Traces 2 and 3 start together: their ids order them.
        store
            .insert(&[
                trace(1, 100),
                trace(2, 200),
                trace(3, 200),
                trace(4, 300),
                trace(5, 400),
            ])
            .unwrap();
        let query = |before| TraceQuery {
            limit: 2,
            before,
            ..Default::default()
        };

        let (first, next) = page(&store, &query(None));
        assert_eq!(first, [5, 4]);
        // A newer trace arrives between pages.
        store.insert(&[trace(6, 500)]).unwrap();
        let (second, next) = page(&store, &query(next));
        assert_eq!(second, [3, 2]);
        let (third, next) = page(&store, &query(next));
        assert_eq!(third, [1]);
        assert_eq!(next, None, "no more");

        // A page that ends with the last trace has no next either.
        let (all, next) = page(
            &store,
            &TraceQuery {
                limit: 6,
                ..Default::default()
            },
        );
        assert_eq!(all, [6, 5, 4, 3, 2, 1]);
        assert_eq!(next, None);

        // Filtered pages.
        let (later, next) = page(
            &store,
            &TraceQuery {
                limit: 1,
                filter: TraceFilter {
                    min_duration_nanos: Some(1),
                    ..Default::default()
                },
                before: page(&store, &query(None)).1,
                ..Default::default()
            },
        );
        assert_eq!(later, [4]);
        assert!(next.is_some());
    }

    #[test]
    fn a_cursor_is_opaque_text() {
        let cursor = TraceCursor {
            started_at_unix_nanos: 1_791_319_775_000_000_000,
            trace_id: TraceId([0xab; 16]),
        };
        assert_eq!(cursor.to_string().parse::<TraceCursor>(), Ok(cursor));
        for bad in ["", "12", "x-abab", "12-abab", "12-zz"] {
            assert!(bad.parse::<TraceCursor>().is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_trace_is_routed_as_the_service_that_handled_it_matched_it() {
        let store = TraceStore::in_memory().await.unwrap();
        let mut gateway = Arc::unwrap_or_clone(origin("api"));
        gateway.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
            name: scope::GATEWAY_LEGACY.into(),
            ..Default::default()
        });
        let (gateway, users) = (Arc::new(gateway), origin("users"));
        let span = |trace, span, parent, kind, route| S {
            trace,
            span,
            parent,
            kind,
            route,
            ..S::default()
        };
        let route = |trace: u8| {
            let rows = store.list_traces(&TraceQuery::default()).unwrap().traces;
            let row = rows.iter().find(|r| r.trace_id == TraceId([trace; 16]));
            row.unwrap().route.clone()
        };
        store
            .insert(&[
                // The service's, not the gateway's catch-all.
                item(&gateway, span(1, 1, 0, SpanKind::Server, Some("/{*rest}"))),
                item(&gateway, span(1, 2, 1, SpanKind::Client, None)),
                item(&users, span(1, 3, 2, SpanKind::Server, Some("/users/:id"))),
                // No service answered: the gateway's.
                item(&gateway, span(2, 1, 0, SpanKind::Server, Some("/users"))),
                // Not through a gateway: the root's.
                item(&users, span(3, 1, 0, SpanKind::Server, Some("/users"))),
                // A gateway that matched no route.
                item(&gateway, span(4, 1, 0, SpanKind::Server, None)),
                // A service that names none: the gateway's.
                item(&gateway, span(5, 1, 0, SpanKind::Server, Some("/me"))),
                item(&users, span(5, 2, 1, SpanKind::Server, None)),
            ])
            .unwrap();
        assert_eq!(route(1), "/users/:id");
        assert_eq!(route(2), "/users");
        assert_eq!(route(3), "/users");
        assert_eq!(route(4), "");
        assert_eq!(route(5), "/me");

        // The handling span arrives after its root.
        store
            .insert(&[item(
                &users,
                span(2, 2, 1, SpanKind::Server, Some("/other")),
            )])
            .unwrap();
        assert_eq!(route(2), "/other");
    }

    fn payload(origin: &Arc<Origin>, trace: u8, span: u8, time: u64, body: &str) -> Item {
        let record = LogRecord {
            trace_id: if trace == 0 { vec![] } else { vec![trace; 16] },
            span_id: if span == 0 { vec![] } else { vec![span; 8] },
            time_unix_nano: time,
            event_name: encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
            body: Some(AnyValue {
                value: Some(any_value::Value::StringValue(body.into())),
            }),
            ..Default::default()
        };
        Item::Log(LogItem::new(origin.clone(), record))
    }

    /// A line the hub stored in trace `trace`.
    fn line(trace: u8, time: u64, body: &str) -> NewLog {
        let record = LogRecord {
            trace_id: vec![trace; 16],
            time_unix_nano: time,
            body: Some(AnyValue {
                value: Some(any_value::Value::StringValue(body.into())),
            }),
            ..Default::default()
        };
        NewLog {
            workspace: "default".into(),
            time_unix_nanos: time,
            service: "orders".into(),
            trace_id: Some(vec![trace; 16]),
            body: body.into(),
            record: record.encode_to_vec(),
            ..Default::default()
        }
    }

    fn bodies(trace: &StoredTrace) -> Vec<String> {
        trace
            .resource_logs
            .iter()
            .flat_map(|rl| &rl.scope_logs)
            .flat_map(|sl| &sl.log_records)
            .filter_map(|r| match r.body.as_ref()?.value.as_ref()? {
                any_value::Value::StringValue(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn payload_batches_leave_span_summaries_alone() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        let list = || store.list_traces(&TraceQuery::default()).unwrap().traces;

        store
            .insert(&[payload(&users, 1, 1, 110, "request")])
            .unwrap();
        assert!(list().is_empty());
        store.insert(&[item(&users, S::default())]).unwrap();
        assert_eq!(list()[0].payload_count, 1);

        // A separate payload export must not rebuild the existing summary.
        store
            .conn()
            .execute_batch(
                "CREATE TEMP TRIGGER protect_summary BEFORE DELETE ON trace_summaries
                 BEGIN SELECT RAISE(ABORT, 'unexpected summary deletion'); END;",
            )
            .unwrap();
        let cursor = store.cursor();
        store
            .insert(&[payload(&users, 1, 1, 180, "response")])
            .unwrap();
        assert!(store.cursor() > cursor);
        let row = &list()[0];
        assert_eq!((row.span_count, row.payload_count), (1, 2));
        assert_eq!(bodies(&get(&store, 1).unwrap()), ["request", "response"]);

        store
            .conn()
            .execute_batch("DROP TRIGGER protect_summary")
            .unwrap();
        store
            .insert(&[item(
                &users,
                S {
                    span: 2,
                    parent: 1,
                    error: true,
                    ..S::default()
                },
            )])
            .unwrap();
        let row = &list()[0];
        assert_eq!((row.span_count, row.payload_count), (2, 2));
        assert!(row.is_error);
    }

    #[tokio::test]
    async fn payload_events_and_lines_join_their_trace() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        let Item::Log(mut other) = payload(&users, 1, 1, 130, "not a payload") else {
            unreachable!()
        };
        other.record.event_name = String::new();
        store
            .insert(&[
                item(&users, S::default()),
                payload(&users, 1, 1, 150, "third"),
                payload(&users, 1, 0, 120, "first"),
                payload(&users, 2, 1, 10, "other trace"),
                payload(&users, 0, 0, 10, "untraced"),
                Item::Log(other),
            ])
            .unwrap();
        store.append_logs(&[line(1, 140, "second")]).unwrap();

        // Grouped by resource, each by time.
        let trace = get(&store, 1).unwrap();
        assert_eq!(bodies(&trace), ["first", "third", "second"]);
        assert_eq!(trace.resource_logs[0].resource, users.resource);
        assert_eq!(trace.resource_logs[1].resource, origin("orders").resource);
        let row = &store.list_traces(&TraceQuery::default()).unwrap().traces[0];
        assert_eq!((row.log_count, row.payload_count), (1, 2));
        assert_eq!(row.span_count, 1);

        // A trace with only payload events is stored but not listed.
        assert_eq!(bodies(&get(&store, 2).unwrap()), ["other trace"]);
        assert!(get(&store, 2).unwrap().resource_spans.is_empty());
        assert_eq!(
            store
                .list_traces(&TraceQuery::default())
                .unwrap()
                .traces
                .len(),
            1
        );
        assert_eq!(store.payload_event_count().unwrap(), 3);
    }

    #[tokio::test]
    async fn a_lines_logger_is_its_scope() {
        let store = TraceStore::in_memory().await.unwrap();
        store
            .insert(&[item(&origin("orders"), S::default())])
            .unwrap();
        store
            .append_logs(&[NewLog {
                scope: "billing".into(),
                ..line(1, 140, "charged")
            }])
            .unwrap();
        let trace = get(&store, 1).unwrap();
        let scopes: Vec<_> = trace.resource_logs[0]
            .scope_logs
            .iter()
            .map(|sl| sl.scope.as_ref().map(|s| s.name.as_str()))
            .collect();
        assert_eq!(scopes, [Some("billing")]);
    }

    #[tokio::test]
    async fn gc_keeps_resources_used_only_by_older_spans_or_payloads() {
        let store = TraceStore::in_memory().await.unwrap();
        let busy = origin("busy");
        let mut items = vec![
            item(&origin("span"), S::default()),
            payload(&origin("payload"), 1, 1, 100, "old"),
        ];
        // Push both references beyond the recent rows checked first.
        for trace in 2..=3 {
            for span in 1..=150 {
                items.push(item(
                    &busy,
                    S {
                        trace,
                        span,
                        ..S::default()
                    },
                ));
                items.push(payload(&busy, trace, span, 200, "new"));
            }
        }
        store.insert(&items).unwrap();
        // The span already exists. Its duplicate's resource is unreferenced.
        store
            .insert(&[item(&origin("unused"), S::default())])
            .unwrap();
        store.gc().unwrap();

        let conn = store.conn();
        let mut stmt = conn
            .prepare("SELECT service_name FROM resources ORDER BY service_name")
            .unwrap();
        let names = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(names, ["busy", "payload", "span"]);
    }

    #[tokio::test]
    async fn gc_drops_payload_events_with_their_trace() {
        let store = TraceStore::in_memory().await.unwrap();
        let o = origin("users");
        let mut items = vec![payload(&o, 1, 1, 1, "old")];
        items.push(item(
            &o,
            S {
                start: 0,
                end: 1,
                ..S::default()
            },
        ));
        for i in 0..MAX_TRACES {
            let mut trace_id = vec![0xff; 16];
            trace_id[..8].copy_from_slice(&i.to_be_bytes());
            let span = Span {
                trace_id,
                span_id: vec![1; 8],
                start_time_unix_nano: i + 10,
                end_time_unix_nano: i + 11,
                ..Default::default()
            };
            items.push(Item::Span(SpanItem::new(o.clone(), span).unwrap()));
        }
        store.insert(&items).unwrap();
        store.gc().unwrap();
        assert!(get(&store, 1).is_none());
        assert_eq!(store.payload_event_count().unwrap(), 0);
    }

    #[tokio::test]
    async fn clearing_a_checkout_drops_its_payload_events() {
        let store = TraceStore::in_memory().await.unwrap();
        let o = origin("users");
        store
            .insert_for(
                "default",
                &[item(&o, S::default()), payload(&o, 1, 1, 150, "gone")],
            )
            .unwrap();
        store.clear("default").unwrap();
        assert_eq!(store.payload_event_count().unwrap(), 0);
        let resources: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM resources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(resources, 0);
    }

    #[test]
    fn traces_stored_before_are_given_the_checkout_their_records_name() {
        use encore_migrate::rusqlite::{Connection, params};
        let conn = Connection::open_in_memory().unwrap();
        for up in [
            include_str!("migrations/1_trace_schema.up.sql"),
            include_str!("migrations/2_otlp_schema.up.sql"),
            include_str!("migrations/3_logs.up.sql"),
        ] {
            conn.execute_batch(up).unwrap();
        }
        conn.execute(
            "INSERT INTO resources (id, resource, scope, service_name) VALUES (1, x'', x'', 'orders')",
            [],
        )
        .unwrap();
        for n in [1u8, 2] {
            let id = vec![n; 16];
            conn.execute(
                "INSERT INTO spans (trace_id, span_id, seq, resource_id, name, kind,
                                    start_unix_nanos, end_unix_nanos, status_code, state, span)
                 VALUES (?1, ?2, ?3, 1, 'root', 2, 100, 200, 0, 1, x'')",
                params![id, vec![n; 8], n as i64],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO trace_summaries (trace_id, service_name, root_name,
                     started_at_unix_nanos, duration_nanos, is_error, span_count, in_progress_count)
                 VALUES (?1, 'orders', 'root', 100, 100, 0, 1, 0)",
                params![id],
            )
            .unwrap();
        }
        // Only the first trace is named by a record.
        conn.execute(
            "INSERT INTO logs (seq, workspace, time_unix_nanos, severity, event_name, service,
                               trace_id, entry, body, record)
             VALUES (10, 'feature', 1, 9, '', 'orders', ?1, '', 'charged', x'')",
            params![vec![1u8; 16]],
        )
        .unwrap();

        conn.execute_batch(include_str!("migrations/4_traces_by_workspace.up.sql"))
            .unwrap();
        let workspace_of = |table: &str, n: u8| -> String {
            conn.query_row(
                &format!("SELECT workspace FROM {table} WHERE trace_id = ?1"),
                params![vec![n; 16]],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(workspace_of("spans", 1), "feature");
        assert_eq!(workspace_of("trace_summaries", 1), "feature");
        assert_eq!(workspace_of("spans", 2), "");
        assert_eq!(workspace_of("trace_summaries", 2), "");

        // And back.
        conn.execute_batch(include_str!("migrations/4_traces_by_workspace.down.sql"))
            .unwrap();
    }

    #[test]
    fn traces_stored_unfinished_are_dropped() {
        use encore_migrate::rusqlite::{Connection, params};
        let conn = Connection::open_in_memory().unwrap();
        for up in [
            include_str!("migrations/1_trace_schema.up.sql"),
            include_str!("migrations/2_otlp_schema.up.sql"),
            include_str!("migrations/3_logs.up.sql"),
            include_str!("migrations/4_traces_by_workspace.up.sql"),
            include_str!("migrations/5_payload_events.up.sql"),
        ] {
            conn.execute_batch(up).unwrap();
        }
        conn.execute(
            "INSERT INTO resources (id, resource, scope, service_name) VALUES (1, x'', x'', 'orders')",
            [],
        )
        .unwrap();
        // Trace 1 finished; trace 2 has an aborted span.
        for (n, span, state) in [(1u8, 1u8, 1), (2, 1, 1), (2, 2, 2)] {
            conn.execute(
                "INSERT INTO spans (trace_id, span_id, seq, resource_id, name, kind,
                                    start_unix_nanos, end_unix_nanos, status_code, state, span)
                 VALUES (?1, ?2, 1, 1, 'root', 2, 100, 200, 0, ?3, x'')",
                params![vec![n; 16], vec![span; 8], state],
            )
            .unwrap();
        }
        for n in [1u8, 2] {
            conn.execute(
                "INSERT INTO trace_summaries (trace_id, service_name, root_name,
                     started_at_unix_nanos, duration_nanos, is_error, span_count, in_progress_count)
                 VALUES (?1, 'orders', 'root', 100, 100, 0, 1, 0)",
                params![vec![n; 16]],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO payload_events (trace_id, seq, resource_id, time_unix_nanos, record)
                 VALUES (?1, 2, 1, 150, x'')",
                params![vec![n; 16]],
            )
            .unwrap();
        }

        conn.execute_batch(include_str!("migrations/6_finished_spans_only.up.sql"))
            .unwrap();
        let traces = |table: &str| -> Vec<Vec<u8>> {
            let mut stmt = conn
                .prepare(&format!("SELECT DISTINCT trace_id FROM {table}"))
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        for table in ["spans", "trace_summaries", "payload_events"] {
            assert_eq!(traces(table), [vec![1u8; 16]], "{table}");
        }

        // And back.
        conn.execute_batch(include_str!("migrations/6_finished_spans_only.down.sql"))
            .unwrap();
    }

    /// `item` with the attributes `attrs` added: text, or an integer.
    fn with_attrs(item: Item, attrs: &[(&str, Result<&str, i64>)]) -> Item {
        let Item::Span(mut s) = item else {
            unreachable!()
        };
        for (key, value) in attrs {
            s.span.attributes.push(KeyValue {
                key: key.to_string(),
                value: Some(AnyValue {
                    value: Some(match value {
                        Ok(text) => any_value::Value::StringValue(text.to_string()),
                        Err(n) => any_value::Value::IntValue(*n),
                    }),
                }),
            });
        }
        Item::Span(s)
    }

    #[tokio::test]
    async fn request_spans_follow_late_handlers_and_survive_migration() {
        use encore_telemetry::semconv::attr;
        let store = TraceStore::in_memory().await.unwrap();
        let mut gateway = Arc::unwrap_or_clone(origin("api"));
        gateway.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
            name: scope::GATEWAY_EDGE.into(),
            ..Default::default()
        });
        let server = |span, parent| S {
            span,
            parent,
            kind: SpanKind::Server,
            ..S::default()
        };
        let list = || store.list_traces(&TraceQuery::default()).unwrap().traces;
        store
            .insert(&[with_attrs(
                item(&Arc::new(gateway), server(1, 0)),
                &[
                    (attr::HTTP_REQUEST_METHOD, Ok("GET")),
                    (attr::URL_PATH, Ok("/users/{id}")),
                ],
            )])
            .unwrap();
        assert_eq!(list()[0].path, "/users/{id}");

        store
            .insert(&[with_attrs(
                item(&origin("users"), server(2, 1)),
                &[(attr::URL_PATH, Ok("/users/42"))],
            )])
            .unwrap();
        let current = list();
        assert_eq!(current[0].method, "GET");
        assert_eq!(current[0].path, "/users/42");
        let ids = || {
            store
                .conn()
                .query_row(
                    "SELECT root_span_id, handler_span_id FROM trace_summaries",
                    [],
                    |row| {
                        Ok((
                            row.get::<_, Option<Vec<u8>>>(0)?,
                            row.get::<_, Option<Vec<u8>>>(1)?,
                        ))
                    },
                )
                .unwrap()
        };
        assert_eq!(ids(), (Some(vec![1; 8]), Some(vec![2; 8])));

        // A pre-migration summary has no IDs and should list identically.
        store
            .conn()
            .execute_batch(include_str!("migrations/15_request_spans.down.sql"))
            .unwrap();
        store
            .conn()
            .execute_batch(include_str!("migrations/15_request_spans.up.sql"))
            .unwrap();
        assert_eq!(ids(), (None, None));
        assert_eq!(list(), current);
    }

    #[tokio::test]
    async fn a_trace_says_what_its_root_handled() {
        use encore_telemetry::semconv::attr;
        let store = TraceStore::in_memory().await.unwrap();
        let scoped = |service: &str| {
            let mut origin = Arc::unwrap_or_clone(origin(service));
            origin.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
                name: scope::GATEWAY_LEGACY.into(),
                ..Default::default()
            });
            Arc::new(origin)
        };
        let (gateway, users, payments) = (scoped("api"), scoped("users"), scoped("payments"));
        let server = |trace, span, parent| S {
            trace,
            span,
            parent,
            kind: SpanKind::Server,
            ..S::default()
        };
        store
            .insert(&[
                // Through the gateway, which records the route's template as
                // its path; the service's hop the path requested.
                with_attrs(
                    item(&gateway, server(1, 1, 0)),
                    &[
                        (attr::HTTP_REQUEST_METHOD, Ok("GET")),
                        (attr::URL_PATH, Ok("/users/{id}")),
                    ],
                ),
                with_attrs(
                    item(&users, server(1, 2, 1)),
                    &[
                        (attr::HTTP_REQUEST_METHOD, Ok("GET")),
                        (attr::URL_PATH, Ok("/users/42")),
                    ],
                ),
                // A gRPC call.
                with_attrs(
                    item(&payments, server(2, 1, 0)),
                    &[
                        (attr::HTTP_REQUEST_METHOD, Ok("POST")),
                        (attr::URL_PATH, Ok("/payments.v1.Payments/Charge")),
                        (attr::ENCORE_REQUEST_PROTOCOL, Ok("grpc")),
                        (attr::ENCORE_GRPC_STATUS_CODE, Err(3)),
                    ],
                ),
                // A GraphQL request.
                with_attrs(
                    item(&users, server(3, 1, 0)),
                    &[
                        (attr::HTTP_REQUEST_METHOD, Ok("POST")),
                        (attr::URL_PATH, Ok("/graphql")),
                        (attr::ENCORE_REQUEST_PROTOCOL, Ok("graphql")),
                        (attr::ENCORE_GRAPHQL_OPERATION_TYPE, Ok("query")),
                        (attr::ENCORE_GRAPHQL_OPERATION_NAME, Ok("GetUser")),
                        (attr::ENCORE_GRAPHQL_ERROR_COUNT, Err(2)),
                    ],
                ),
                // A delivery.
                with_attrs(
                    item(
                        &users,
                        S {
                            trace: 4,
                            name: "process welcome",
                            ..S::default()
                        },
                    ),
                    &[(attr::ENCORE_PUBSUB_SUBSCRIPTION, Ok("welcome"))],
                ),
                // No request at all.
                item(
                    &users,
                    S {
                        trace: 5,
                        ..S::default()
                    },
                ),
            ])
            .unwrap();
        let rows = store.list_traces(&TraceQuery::default()).unwrap().traces;
        let row = |trace: u8| {
            rows.iter()
                .find(|r| r.trace_id == TraceId([trace; 16]))
                .unwrap()
        };

        let http = row(1);
        assert_eq!(http.kind, TraceKind::Http);
        assert_eq!(
            (http.method.as_str(), http.path.as_str()),
            ("GET", "/users/42")
        );
        assert_eq!((http.grpc_status_code, http.graphql.as_ref()), (None, None));

        let grpc = row(2);
        assert_eq!(grpc.kind, TraceKind::Grpc);
        assert_eq!(grpc.grpc_status_code, Some(3));

        let graphql = row(3);
        assert_eq!(graphql.kind, TraceKind::Graphql);
        assert_eq!(
            graphql.graphql,
            Some(GraphqlOperation {
                operation_type: "query".into(),
                name: "GetUser".into(),
                error_count: Some(2),
            })
        );

        assert_eq!(row(4).kind, TraceKind::Pubsub);
        assert_eq!(row(5).kind, TraceKind::Unspecified);
        assert_eq!(row(5).method, "");
    }

    #[tokio::test]
    async fn a_trace_says_how_its_request_came_in() {
        use encore_telemetry::semconv::attr;
        let store = TraceStore::in_memory().await.unwrap();
        let scoped = |service: &str, scope: &str| {
            let mut origin = Arc::unwrap_or_clone(origin(service));
            origin.scope = Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
                name: scope.into(),
                ..Default::default()
            });
            Arc::new(origin)
        };
        let hop = scope::GATEWAY_LEGACY;
        let (call, legacy_call, gateway, users) = (
            scoped("encore.daemon", scope::RUNTIME),
            scoped("encore-daemon", LEGACY_CALL_SCOPE),
            scoped("api", hop),
            scoped("users", hop),
        );
        let span = |trace, span, parent, kind| S {
            trace,
            span,
            parent,
            kind,
            ..S::default()
        };
        let get = [(attr::HTTP_REQUEST_METHOD, Ok("GET"))];
        let through_api = [
            (attr::HTTP_REQUEST_METHOD, Ok("GET")),
            (attr::ENCORE_GATEWAY_NAME, Ok("api")),
        ];
        store
            .insert(&[
                // curl, through the gateway, which records no user agent; the
                // service's hop does.
                with_attrs(
                    item(&gateway, span(1, 1, 0, SpanKind::Server)),
                    &through_api,
                ),
                with_attrs(
                    item(&users, span(1, 2, 1, SpanKind::Server)),
                    &[(attr::USER_AGENT_ORIGINAL, Ok("curl/8.7.1"))],
                ),
                // The dashboard, through the gateway.
                with_attrs(
                    item(&call, span(2, 1, 0, SpanKind::Client)),
                    &[
                        (attr::HTTP_REQUEST_METHOD, Ok("GET")),
                        (attr::ENCORE_CALL_CLIENT_KIND, Ok("dashboard")),
                    ],
                ),
                with_attrs(
                    item(&gateway, span(2, 2, 1, SpanKind::Server)),
                    &through_api,
                ),
                // An MCP client, straight to the service.
                with_attrs(
                    item(&call, span(3, 1, 0, SpanKind::Client)),
                    &[
                        (attr::HTTP_REQUEST_METHOD, Ok("GET")),
                        (attr::ENCORE_CALL_CLIENT_KIND, Ok("mcp")),
                        (attr::ENCORE_CALL_CLIENT_NAME, Ok("claude-code")),
                    ],
                ),
                with_attrs(item(&users, span(3, 2, 1, SpanKind::Server)), &get),
                // A call from before calls said who made them.
                with_attrs(item(&legacy_call, span(4, 1, 0, SpanKind::Client)), &get),
                with_attrs(item(&users, span(4, 2, 1, SpanKind::Server)), &get),
                // No request at all.
                item(&origin("users"), span(5, 1, 0, SpanKind::Internal)),
            ])
            .unwrap();
        let rows = store.list_traces(&TraceQuery::default()).unwrap().traces;
        let row = |trace: u8| {
            rows.iter()
                .find(|r| r.trace_id == TraceId([trace; 16]))
                .unwrap()
        };
        let caller = |kind, name: &str, user_agent: &str| {
            Some(TraceCaller {
                kind,
                name: name.into(),
                user_agent: user_agent.into(),
            })
        };

        assert_eq!(row(1).gateway, "api");
        assert_eq!(
            row(1).caller,
            caller(CallerKind::External, "", "curl/8.7.1")
        );
        assert_eq!(row(2).gateway, "api");
        assert_eq!(row(2).caller, caller(CallerKind::Dashboard, "", ""));
        assert_eq!(row(3).gateway, "");
        assert_eq!(row(3).caller, caller(CallerKind::Mcp, "claude-code", ""));
        assert_eq!(row(4).caller, caller(CallerKind::Cli, "", ""));
        assert_eq!((row(5).gateway.as_str(), &row(5).caller), ("", &None));
    }

    #[tokio::test]
    async fn a_trace_has_its_roots_status_code() {
        let store = TraceStore::in_memory().await.unwrap();
        let users = origin("users");
        let Item::Span(mut answered) = item(&users, S::default()) else {
            unreachable!()
        };
        answered.span.attributes.push(KeyValue {
            key: encore_telemetry::semconv::attr::HTTP_RESPONSE_STATUS_CODE.into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::IntValue(404)),
            }),
        });
        let unanswered = item(
            &users,
            S {
                trace: 2,
                ..S::default()
            },
        );
        store.insert(&[Item::Span(answered), unanswered]).unwrap();
        let status = |trace: u8| {
            let rows = store.list_traces(&TraceQuery::default()).unwrap().traces;
            let row = rows.iter().find(|r| r.trace_id == TraceId([trace; 16]));
            row.unwrap().status_code
        };
        assert_eq!((status(1), status(2)), (404, 0));
    }
}
