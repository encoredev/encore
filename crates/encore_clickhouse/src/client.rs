//! The HTTP client: one per server, with the user given per request.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Buf, Bytes, BytesMut};
use futures_util::{Stream, StreamExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use url::Url;

use crate::Error;
use crate::error::exception_in;
use crate::rowbinary::{PartialRow, Reader, Short};
use crate::types::Type;
use crate::value::Value;

/// The most requests in flight at once when the config names no limit.
pub const DEFAULT_MAX_CONNECTIONS: usize = 100;

/// Up to this much of a response is held on the server until the query
/// ends, so a query that fails early fails with an HTTP status rather than
/// after rows. Small, so a selective scan's first rows aren't held back for
/// long; an exception after rows is found by its tag (see [`Rows`]).
const RESPONSE_BUFFER: &str = "1048576";

/// A user and password.
#[derive(Clone, Default)]
pub struct Credentials {
    pub user: String,
    pub password: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// The base URL of the server's HTTP interface, such as
    /// `http://127.0.0.1:8123`.
    pub url: String,
    /// The TLS to reach an `https` server with: how its certificate is
    /// verified, and the client's own. The caller builds it, as it does its
    /// other clients'; it should offer `h2` and `http/1.1`. `None` for a
    /// server over plain HTTP, as a local one is: no `https` server is
    /// trusted then.
    pub tls: Option<rustls::ClientConfig>,
    /// The most requests in flight at once; 0 for the default.
    pub max_connections: usize,
    /// The user of requests that name none.
    pub credentials: Option<Credentials>,
}

/// A client of one ClickHouse server. Cheap to clone.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

struct Inner {
    http: reqwest::Client,
    base: Url,
    credentials: Option<Credentials>,
    limit: Arc<Semaphore>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("url", &self.inner.base.as_str())
            .finish_non_exhaustive()
    }
}

/// One query: its SQL, parameters and settings.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub sql: String,
    /// The database unqualified names resolve in; the user's default when
    /// unset.
    pub database: Option<String>,
    /// `param_<name>` values, as text (see [`Value::to_param_text`]).
    pub params: Vec<(String, Vec<u8>)>,
    pub settings: Vec<(String, String)>,
    pub query_id: Option<String>,
    /// Overrides the client's user.
    pub credentials: Option<Credentials>,
}

impl Request {
    pub fn new(sql: impl Into<String>) -> Self {
        Request {
            sql: sql.into(),
            ..Default::default()
        }
    }

    pub fn database(mut self, db: impl Into<String>) -> Self {
        self.database = Some(db.into());
        self
    }

    /// Binds `{name:Type}` to a value.
    pub fn param(mut self, name: impl Into<String>, value: &Value) -> Self {
        self.params.push((name.into(), value.to_param_text()));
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

    pub fn credentials(mut self, c: Credentials) -> Self {
        self.credentials = Some(c);
        self
    }
}

/// What the server reports a query did (`X-ClickHouse-Summary`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub query_id: String,
    pub read_rows: u64,
    pub read_bytes: u64,
    pub written_rows: u64,
    pub written_bytes: u64,
    pub result_rows: u64,
    pub elapsed_ns: u64,
}

impl Summary {
    fn from_headers(h: &reqwest::header::HeaderMap) -> Summary {
        let mut s = Summary {
            query_id: header(h, "x-clickhouse-query-id").unwrap_or_default(),
            ..Default::default()
        };
        let Some(json) = header(h, "x-clickhouse-summary") else {
            return s;
        };
        let Ok(serde_json::Value::Object(m)) = serde_json::from_str::<serde_json::Value>(&json)
        else {
            return s;
        };
        let num = |k: &str| -> u64 {
            match m.get(k) {
                Some(serde_json::Value::String(v)) => v.parse().unwrap_or(0),
                Some(serde_json::Value::Number(n)) => n.as_u64().unwrap_or(0),
                _ => 0,
            }
        };
        s.read_rows = num("read_rows");
        s.read_bytes = num("read_bytes");
        s.written_rows = num("written_rows");
        s.written_bytes = num("written_bytes");
        s.result_rows = num("result_rows");
        s.elapsed_ns = num("elapsed_ns");
        s
    }
}

fn header(h: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    h.get(name)?.to_str().ok().map(str::to_string)
}

/// A result column.
#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    /// The type's name as the server gave it.
    pub type_name: String,
    pub ty: Type,
}

/// The TLS of a client given none: it trusts no server, so a call to an
/// `https` URL fails at its handshake.
///
/// reqwest's own TLS is not left to stand in for it. That verifies with the
/// system's CA certificates, and a client of it does not build on a Linux
/// machine that has none, whatever its URL.
fn no_tls() -> rustls::ClientConfig {
    rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("aws-lc-rs supports rustls's default protocol versions")
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth()
}

impl Client {
    pub fn new(cfg: ClientConfig) -> Result<Client, Error> {
        let base = Url::parse(&cfg.url)
            .map_err(|e| Error::InvalidArgument(format!("ClickHouse URL {:?}: {e}", cfg.url)))?;
        if !matches!(base.scheme(), "http" | "https") {
            return Err(Error::InvalidArgument(format!(
                "ClickHouse URL {:?}: the scheme must be http or https",
                cfg.url
            )));
        }
        let mut b = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            // Below ClickHouse's own keep-alive timeout, so a pooled
            // connection is not reused just as the server closes it.
            .pool_idle_timeout(Duration::from_secs(2))
            .tcp_nodelay(true);
        b = b.tls_backend_preconfigured(cfg.tls.unwrap_or_else(no_tls));
        let http = b
            .build()
            .map_err(|e| Error::InvalidArgument(format!("build the HTTP client: {e}")))?;
        let max = if cfg.max_connections == 0 {
            DEFAULT_MAX_CONNECTIONS
        } else {
            cfg.max_connections
        };
        Ok(Client {
            inner: Arc::new(Inner {
                http,
                base,
                credentials: cfg.credentials,
                limit: Arc::new(Semaphore::new(max)),
            }),
        })
    }

    /// The server's base URL.
    pub fn url(&self) -> &Url {
        &self.inner.base
    }

    /// Whether the server answers (`GET /ping`).
    pub async fn ping(&self) -> Result<(), Error> {
        let url = self
            .inner
            .base
            .join("ping")
            .map_err(|e| Error::InvalidArgument(e.to_string()))?;
        let resp = self.inner.http.get(url).send().await.map_err(transport)?;
        if resp.status().is_success() {
            Ok(())
        } else {
            Err(Error::Unavailable(format!("ping: {}", resp.status())))
        }
    }

    /// Runs a query and streams its rows.
    pub async fn query(&self, req: Request) -> Result<Rows, Error> {
        let mut req = req;
        default_setting(&mut req, "default_format", "RowBinaryWithNamesAndTypes");
        default_setting(&mut req, "output_format_binary_write_json_as_string", "1");
        default_setting(&mut req, "http_response_buffer_size", RESPONSE_BUFFER);
        let body = req.sql.clone().into_bytes();
        let (resp, permit) = self.send(&req, None, body).await?;
        let summary = Summary::from_headers(resp.headers());
        // The marker an exception after streamed rows starts with: without
        // it, the exception's text could be read as rows.
        let marker = header(resp.headers(), "x-clickhouse-exception-tag")
            .map(|tag| format!("__exception__\r\n{tag}").into_bytes());
        let mut rows = Rows {
            columns: Arc::from(Vec::new()),
            stream: Box::pin(resp.bytes_stream()),
            buf: BytesMut::new(),
            done: false,
            summary,
            marker,
            scanned: 0,
            exception: None,
            max_row_bytes: None,
            _permit: permit,
        };
        rows.read_header().await?;
        Ok(rows)
    }

    /// Runs a statement, discarding any result.
    pub async fn exec(&self, req: Request) -> Result<Summary, Error> {
        let body = req.sql.clone().into_bytes();
        let (resp, _permit) = self.send(&req, None, body).await?;
        let summary = Summary::from_headers(resp.headers());
        // Read the body to its end: an exception after a streamed start
        // shows up in it.
        let body = resp.bytes().await.map_err(transport)?;
        if let Some(e) = exception_in(tail(&body)) {
            return Err(e);
        }
        Ok(summary)
    }

    /// Inserts rows into a table as `JSONEachRow`: each row's values are
    /// for `columns`, in order. A `None` leaves the column out of that row,
    /// which gives it the column's default; `Some(Value::Null)` is a NULL
    /// (the default too, for a column that isn't `Nullable`). `req.sql` is
    /// ignored.
    pub async fn insert(
        &self,
        req: Request,
        table: &str,
        columns: &[String],
        rows: &[Vec<Option<Value>>],
    ) -> Result<Summary, Error> {
        if columns.is_empty() {
            return Err(Error::InvalidArgument(
                "an insert needs at least one column".into(),
            ));
        }
        let mut sql = format!("INSERT INTO {} (", quote_table(table)?);
        for (i, c) in columns.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&quote_ident(c));
        }
        sql.push_str(") FORMAT JSONEachRow");

        let mut body = String::new();
        for row in rows {
            if row.len() != columns.len() {
                return Err(Error::InvalidArgument(format!(
                    "a row has {} values for {} columns",
                    row.len(),
                    columns.len()
                )));
            }
            body.push('{');
            let mut first = true;
            for (c, v) in columns.iter().zip(row) {
                let Some(v) = v else { continue };
                if !first {
                    body.push(',');
                }
                first = false;
                body.push_str(&serde_json::Value::String(c.clone()).to_string());
                body.push(':');
                v.write_json(&mut body);
            }
            body.push_str("}\n");
        }
        let mut req = req;
        req.sql = sql;
        default_setting(&mut req, "date_time_input_format", "best_effort");
        // Tuples are written as arrays, named ones too.
        default_setting(&mut req, "input_format_json_named_tuples_as_objects", "0");
        default_setting(&mut req, "input_format_defaults_for_omitted_fields", "1");
        let (resp, _permit) = self.send(&req, Some(()), body.into_bytes()).await?;
        let summary = Summary::from_headers(resp.headers());
        let body = resp.bytes().await.map_err(transport)?;
        if let Some(e) = exception_in(tail(&body)) {
            return Err(e);
        }
        Ok(summary)
    }

    /// POSTs a request. With `data`, the SQL goes in the URL and `body` is the
    /// statement's data; otherwise `body` is the SQL.
    async fn send(
        &self,
        req: &Request,
        data: Option<()>,
        body: Vec<u8>,
    ) -> Result<(reqwest::Response, OwnedSemaphorePermit), Error> {
        let permit = self
            .inner
            .limit
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::Unavailable("the client is closed".into()))?;

        let mut url = self.inner.base.clone();
        let mut q = String::new();
        let mut add = |k: &[u8], v: &[u8]| {
            if !q.is_empty() {
                q.push('&');
            }
            q.extend(url::form_urlencoded::byte_serialize(k));
            q.push('=');
            q.extend(url::form_urlencoded::byte_serialize(v));
        };
        if let Some(db) = &req.database {
            add(b"database", db.as_bytes());
        }
        if let Some(id) = &req.query_id {
            add(b"query_id", id.as_bytes());
        }
        if data.is_some() {
            add(b"query", req.sql.as_bytes());
        }
        for (k, v) in &req.settings {
            add(k.as_bytes(), v.as_bytes());
        }
        for (k, v) in &req.params {
            let key = format!("param_{k}");
            add(key.as_bytes(), v);
        }
        url.set_query(if q.is_empty() { None } else { Some(&q) });

        let mut r = self.inner.http.post(url).body(body);
        if let Some(c) = req.credentials.as_ref().or(self.inner.credentials.as_ref()) {
            r = r
                .header("X-ClickHouse-User", &c.user)
                .header("X-ClickHouse-Key", &c.password);
        }
        let resp = r.send().await.map_err(transport)?;
        if !resp.status().is_success() {
            let code =
                header(resp.headers(), "x-clickhouse-exception-code").and_then(|c| c.parse().ok());
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            if text.trim().is_empty() {
                return Err(Error::Server {
                    code: code.unwrap_or_default(),
                    name: String::new(),
                    message: format!("ClickHouse answered {status}"),
                });
            }
            return Err(Error::from_exception(&text, code));
        }
        Ok((resp, permit))
    }
}

/// Sets a setting the request doesn't set itself.
fn default_setting(req: &mut Request, name: &str, value: &str) {
    if !req.settings.iter().any(|(k, _)| k == name) {
        req.settings.push((name.into(), value.into()));
    }
}

/// The last few KiB of a body, where an exception after streamed rows is.
fn tail(b: &[u8]) -> &[u8] {
    &b[b.len().saturating_sub(64 * 1024)..]
}

fn transport(e: reqwest::Error) -> Error {
    if e.is_connect() || e.is_timeout() {
        Error::Unavailable(error_chain(&e))
    } else if e.is_body() || e.is_decode() {
        Error::Decode(error_chain(&e))
    } else {
        Error::Unavailable(error_chain(&e))
    }
}

fn error_chain(e: &dyn std::error::Error) -> String {
    let mut s = e.to_string();
    let mut src = e.source();
    while let Some(c) = src {
        s.push_str(": ");
        s.push_str(&c.to_string());
        src = c.source();
    }
    s
}

/// Quotes an identifier with backquotes.
pub fn quote_ident(name: &str) -> String {
    let mut s = String::with_capacity(name.len() + 2);
    s.push('`');
    for c in name.chars() {
        match c {
            '`' => s.push_str("\\`"),
            '\\' => s.push_str("\\\\"),
            c => s.push(c),
        }
    }
    s.push('`');
    s
}

/// Quotes a table name, `db.table` split at its first dot.
pub fn quote_table(table: &str) -> Result<String, Error> {
    let parts: Vec<&str> = match table.split_once('.') {
        Some((db, t)) => vec![db, t],
        None => vec![table],
    };
    if parts.iter().any(|p| p.is_empty()) {
        return Err(Error::InvalidArgument(format!(
            "invalid table name {table:?}"
        )));
    }
    Ok(parts
        .into_iter()
        .map(quote_ident)
        .collect::<Vec<_>>()
        .join("."))
}

/// A query's rows, decoded as they arrive. Dropping it closes the response,
/// which stops a read-only query on the server
/// (`cancel_http_readonly_queries_on_client_close`).
pub struct Rows {
    columns: Arc<[Column]>,
    stream: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
    buf: BytesMut,
    done: bool,
    summary: Summary,
    /// See [`Client::query`].
    marker: Option<Vec<u8>>,
    /// How much of `buf` has been searched for the marker.
    scanned: usize,
    /// The exception the stream ended with, after the rows before it.
    exception: Option<Error>,
    /// See [`Rows::max_row_bytes`].
    max_row_bytes: Option<usize>,
    _permit: OwnedSemaphorePermit,
}

impl std::fmt::Debug for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Rows")
            .field("columns", &self.columns)
            .finish_non_exhaustive()
    }
}

impl Rows {
    pub fn columns(&self) -> &Arc<[Column]> {
        &self.columns
    }

    /// What the server reported when the response started: its query id,
    /// and how much it had read by then.
    pub fn summary(&self) -> &Summary {
        &self.summary
    }

    /// Refuses a row of more than `bytes` as the server encodes it, rather
    /// than decoding it: [`next`](Self::next) decodes only within the first
    /// `bytes` of what has arrived, and fails with [`Error::InvalidArgument`]
    /// once that much has arrived without a whole row in it. What is held is
    /// at most `bytes` and one read from the connection.
    pub fn max_row_bytes(&mut self, bytes: usize) {
        self.max_row_bytes = Some(bytes);
    }

    async fn fill(&mut self) -> Result<bool, Error> {
        if self.exception.is_some() {
            self.done = true;
            return Ok(false);
        }
        match self.stream.next().await {
            Some(Ok(chunk)) => {
                self.buf.extend_from_slice(&chunk);
                self.find_exception();
                Ok(true)
            }
            Some(Err(e)) => {
                self.done = true;
                Err(exception_in(&self.buf).unwrap_or_else(|| transport(e)))
            }
            None => {
                self.done = true;
                Ok(false)
            }
        }
    }

    /// Cuts the buffer at an exception's marker, keeping the exception for
    /// when the rows before it have been read.
    fn find_exception(&mut self) {
        let Some(marker) = &self.marker else { return };
        let from = self.scanned.saturating_sub(marker.len());
        let found = memchr::memmem::find(&self.buf[from..], marker);
        match found {
            Some(at) => {
                let at = from + at;
                let text = self.buf.split_off(at);
                // The block is preceded by a line break.
                if self.buf.ends_with(b"\r\n") {
                    self.buf.truncate(self.buf.len() - 2);
                }
                self.exception = Some(exception_in(&text).unwrap_or_else(|| {
                    Error::from_exception(&String::from_utf8_lossy(&text), None)
                }));
                self.scanned = self.buf.len();
            }
            None => self.scanned = self.buf.len(),
        }
    }

    /// Advances past `n` decoded bytes.
    fn consume(&mut self, n: usize) {
        self.buf.advance(n);
        self.scanned = self.scanned.saturating_sub(n);
    }

    /// The error the stream ended with, with what was left undecoded.
    fn ended(&mut self, what: &str) -> Error {
        if let Some(e) = self.exception.take() {
            return e;
        }
        exception_in(&self.buf).unwrap_or_else(|| Error::Decode(what.into()))
    }

    async fn read_header(&mut self) -> Result<(), Error> {
        loop {
            if !self.buf.is_empty() {
                let mut r = Reader::new(&self.buf);
                match header_of(&mut r) {
                    Ok(cols) => {
                        let used = r.pos;
                        self.consume(used);
                        self.columns = Arc::from(cols);
                        return Ok(());
                    }
                    Err(Short::Incomplete) => {}
                    Err(Short::Invalid(e)) => return Err(exception_in(&self.buf).unwrap_or(e)),
                }
            }
            if self.done {
                // No header at all: a statement with no result.
                if self.buf.is_empty() && self.exception.is_none() {
                    return Ok(());
                }
                return Err(self.ended("truncated header"));
            }
            self.fill().await?;
        }
    }

    /// The next row's values, in column order.
    pub async fn next(&mut self) -> Result<Option<Vec<Value>>, Error> {
        // Keep the bytes until the row is complete so cancelling next()
        // while waiting for a chunk leaves the row readable.
        let mut partial = PartialRow::default();
        loop {
            if !self.buf.is_empty() {
                // Only a row within the limit can be decoded: a larger one
                // reads as incomplete before any of it is copied out.
                let window = match self.max_row_bytes {
                    Some(max) => &self.buf[..self.buf.len().min(max)],
                    None => &self.buf[..],
                };
                let mut r = Reader::resume(window, partial);
                let result = match &*self.columns {
                    [column] => r.value(&column.ty).map(|v| vec![v]),
                    columns => r.values(columns.iter().map(|c| &c.ty)),
                };
                match result {
                    Ok(row) => {
                        let used = r.pos;
                        self.consume(used);
                        return Ok(Some(row));
                    }
                    Err(Short::Incomplete) => {
                        partial = r.partial;
                        // Incomplete with a full window: the row doesn't fit.
                        if let Some(max) = self.max_row_bytes
                            && self.buf.len() >= max
                        {
                            return Err(Error::InvalidArgument(format!(
                                "a row of the result is larger than {max} bytes"
                            )));
                        }
                    }
                    Err(Short::Invalid(e)) => {
                        return Err(self.exception.take().unwrap_or(e));
                    }
                }
            }
            if self.done {
                if self.buf.is_empty() && self.exception.is_none() {
                    return Ok(None);
                }
                return Err(self.ended("truncated row"));
            }
            self.fill().await?;
            // A split exception marker can shorten the previously read bytes.
            if self.exception.is_some() {
                partial = PartialRow::default();
            }
        }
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

fn header_of(r: &mut Reader<'_>) -> Result<Vec<Column>, Short> {
    let n = r.varint()?;
    if n > 100_000 {
        return Err(Short::Invalid(Error::Decode(format!(
            "implausible column count {n}"
        ))));
    }
    let mut names = Vec::with_capacity(n as usize);
    for _ in 0..n {
        names.push(r.string()?);
    }
    let mut cols = Vec::with_capacity(n as usize);
    for name in names {
        let type_name = r.string()?;
        let ty = Type::parse(&type_name)?;
        cols.push(Column {
            name,
            type_name,
            ty,
        });
    }
    Ok(cols)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{FutureExt, stream};

    fn rows(first: &'static [u8], rest: &'static [u8]) -> Rows {
        Rows {
            columns: Arc::from([Column {
                name: "a".into(),
                type_name: "Array(UInt16)".into(),
                ty: Type::Array(Box::new(Type::UInt16)),
            }]),
            stream: Box::pin(stream::once(async move {
                tokio::task::yield_now().await;
                Ok(Bytes::from_static(rest))
            })),
            buf: BytesMut::from(first),
            done: false,
            summary: Summary::default(),
            marker: None,
            scanned: 0,
            exception: None,
            max_row_bytes: None,
            _permit: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
        }
    }

    #[tokio::test]
    async fn cancelled_read_keeps_the_whole_row_and_its_limit() {
        let mut rows = rows(&[2, 1, 0], &[2, 0, 0]);
        assert!(rows.next().now_or_never().is_none());
        rows.max_row_bytes(4);
        assert!(matches!(rows.next().await, Err(Error::InvalidArgument(_))));
        rows.max_row_bytes(5);
        assert_eq!(
            rows.next().await.unwrap(),
            Some(vec![Value::Array(vec![Value::UInt(1), Value::UInt(2)])])
        );
        assert_eq!(rows.next().await.unwrap(), Some(vec![Value::Array(vec![])]));
        assert_eq!(rows.next().await.unwrap(), None);
    }

    #[test]
    fn only_the_complete_exception_tag_ends_the_rows() {
        let marker = b"__exception__\r\nabcdefghijklmnop";
        let data = b"\xff\0__exception__\r\nabcdefghijklmnoq";
        for split in 0..marker.len() {
            let mut rows = rows(b"", b"");
            rows.marker = Some(marker.to_vec());
            rows.buf.extend_from_slice(data);
            rows.buf.extend_from_slice(b"\r\n");
            rows.buf.extend_from_slice(&marker[..split]);
            rows.find_exception();
            assert!(rows.exception.is_none());

            // Some row bytes were consumed while waiting for the next chunk.
            rows.consume(1);
            rows.buf.extend_from_slice(&marker[split..]);
            rows.buf
                .extend_from_slice(b"\nCode: 60. DB::Exception: failed");
            rows.find_exception();
            assert_eq!(&rows.buf[..], &data[1..], "split at {split}");
            assert_eq!(rows.exception.unwrap().code(), Some(60));
        }
    }

    #[tokio::test]
    async fn incomplete_array_at_end_of_stream() {
        let mut truncated = rows(&[3, 1, 0], &[2, 0]);
        assert_eq!(
            truncated.next().await,
            Err(Error::Decode("truncated row".into()))
        );

        // A partial marker initially looks like more elements of the array.
        let mut failed = rows(
            b"\x20\x01\x00\r\n__excep",
            b"tion__\r\ntag\nCode: 60. DB::Exception: failed",
        );
        failed.marker = Some(b"__exception__\r\ntag".to_vec());
        assert_eq!(failed.next().await.unwrap_err().code(), Some(60));
    }
}
