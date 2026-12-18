//! SQL databases: queries run on the runtime's connection pools, and the
//! local proxy connection string for other clients.
//!
//! # Queries
//!
//! A query runs in two calls the first time, as the extended query protocol
//! does, so the host can encode its parameters for the types the server
//! expects: [`encore_postgres_prepare`] takes a connection (from the pool, or
//! the transaction's), prepares the query and describes it; then
//! [`encore_postgres_query`] or [`encore_postgres_exec`] runs it with the
//! encoded parameters. Rows are read in batches with
//! [`encore_postgres_rows_next`]. Once the host knows the parameters' types,
//! [`encore_postgres_run`] does it all in one call, reading the first batch
//! too. A connection keeps the statements prepared on it, so preparing a
//! query again costs no round trip.
//!
//! The calls that wait take an [`EncoreCompletion`]: they block, or report
//! their result through a callback. Values cross the boundary as PostgreSQL
//! encodes them on the wire, for the host to decode: results always in the
//! binary format, parameters in the format the host chose for each.
//!
//! All integers are little-endian, and a `str` or `bytes` is a `u32` length
//! followed by that many bytes:
//!
//! ```text
//! description = nparams:u32 oid:u32*  ncols:u32 (name:str oid:u32)*
//! params      = count:u32 param*
//! param       = tag:u8 …     0 NULL; 1 binary, bytes; 2 text, bytes
//! rows        = count:u32 row*
//! row         = value*       one per column of the description
//! value       = len:i32 …    -1 NULL; else len bytes
//! server_err  = severity:str code:str message:str detail:str hint:str
//!               schema:str table:str column:str datatype:str constraint:str
//! ```
//!
//! # Access
//!
//! A statement or transaction run on a database's pool says what the handle
//! running it may do, as an `ENCORE_POSTGRES_ACCESS_*` constant: read and
//! write, read, or read from the primary. A read one runs on the database's
//! read-only pool if its runtime config has one (a read-primary one only if
//! that pool is on the primary), and otherwise on a connection of the
//! database's pool made read-only. Either way its writes fail with
//! `read_only_sql_transaction` (SQLSTATE 25006), and its transactions are
//! read-only. See [`Pool::with_access`].
//!
//! # Errors
//!
//! An error the server reported returns [`ENCORE_POSTGRES_SERVER_ERROR`]
//! with its fields in `out_server_err`. One reaching the database returns
//! [`ENCORE_POSTGRES_UNAVAILABLE`], and a call its cancel handle cancelled
//! before the server was involved [`ENCORE_POSTGRES_CANCELED`]; both with a
//! message in `out_err`. [`ENCORE_ERR`] is anything else: a statement given
//! the wrong number of parameters, a closed transaction.
//!
//! # Cancellation
//!
//! A blocking call takes a cancel handle, or NULL. Cancelling it with
//! [`encore_postgres_cancel`], from another thread, ends a wait for a
//! connection at once, and asks the server to cancel a running statement,
//! which then fails with `query_canceled` (SQLSTATE 57014): the call still
//! waits for the server, so a connection never returns to the pool with a
//! statement running.
//!
//! # Other clients
//!
//! The runtime also runs a PostgreSQL wire-protocol proxy, started during
//! runtime construction, on a Unix socket in a directory of the process's own
//! (on Windows, or should the socket fail to open, a loopback TCP port). Any
//! ordinary PostgreSQL driver can connect to it with the connection string
//! [`encore_postgres_proxy_conn_string`] returns for an access. The proxy
//! transparently handles authentication and TLS to the real backend, and
//! connects a read one as a read handle's statements run: through the
//! read-only pool's role and server if it would run on that pool, and
//! otherwise to the primary, its session read-only.

use std::ffi::{c_char, c_int};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Weak};

use bytes::BytesMut;
use futures_util::{FutureExt as _, StreamExt as _};
use opentelemetry::trace::FutureExt as _;
use tokio_postgres::types::{Format, IsNull, ToSql, Type, to_sql_checked};
use tokio_postgres::{CancelToken, RowStream, Statement};
use tokio_util::sync::CancellationToken;

use super::abi::*;
use super::telemetry::parent_context;
use crate::names::EncoreName;
use crate::postgres::{
    Access, Error, IsolationLevel, Pool, PooledClient, QuerySpan, Transaction, TransactionOptions,
};

/// Return the local proxy connection string for the named database, for a
/// handle with `access` (an `ENCORE_POSTGRES_ACCESS_*` constant).
///
/// The returned string (e.g.
/// `postgresql://encore:password@/<db>?host=<socket dir>&sslmode=disable`, the
/// directory of a Unix socket; on Windows, loopback TCP:
/// `postgresql://encore:password@127.0.0.1:<port>/<db>?sslmode=disable`) is
/// written to `*out` as an owned, NUL-terminated C string that the caller must
/// release with [`encore_string_free`]. Connecting to it with a standard
/// PostgreSQL client routes through the runtime's managed proxy, which in a
/// container dials the container's infra proxy. A read access's connects as
/// the module docs describe: its session is read-only, so a write fails with
/// SQLSTATE 25006 unless SQL on it turns `default_transaction_read_only` off.
/// Through the read-only pool, its role refuses writes still.
///
/// A connection string is returned even for databases that are not explicitly
/// configured (the proxy resolves them by name on connect), so this call
/// succeeds as long as the database name is valid UTF-8 and the access is
/// known.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be a valid C string. `out`
/// must point to a writable `char*`. `out_err` must be NULL or point to a
/// writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_proxy_conn_string(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    access: c_int,
    out: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "database name") else {
            return ENCORE_ERR;
        };
        let Some(access) = access_of(access, out_err) else {
            return ENCORE_ERR;
        };
        if out.is_null() {
            set_err(out_err, "encore: out pointer must not be null");
            return ENCORE_ERR;
        }

        let db = rt.rt().postgres().database(&EncoreName::from(name));
        *out = owned_cstring(db.proxy_conn_string(access));
        ENCORE_OK
    })
}

// ---------------------------------------------------------------------------
// Queries.
// ---------------------------------------------------------------------------

/// The server reported an error: `out_server_err` holds it, encoded as the
/// module docs describe, and `out_err` its message.
pub const ENCORE_POSTGRES_SERVER_ERROR: c_int = 1;
/// The database could not be reached: no connection, or it was lost.
pub const ENCORE_POSTGRES_UNAVAILABLE: c_int = 2;
/// The call's cancel handle was cancelled before the server was involved.
pub const ENCORE_POSTGRES_CANCELED: c_int = 3;

/// The isolation level of a transaction [`encore_postgres_begin`] begins: the
/// database's default, or the one named.
pub const ENCORE_POSTGRES_ISOLATION_DEFAULT: c_int = 0;
pub const ENCORE_POSTGRES_ISOLATION_READ_COMMITTED: c_int = 1;
pub const ENCORE_POSTGRES_ISOLATION_REPEATABLE_READ: c_int = 2;
pub const ENCORE_POSTGRES_ISOLATION_SERIALIZABLE: c_int = 3;

/// `READ ONLY`: a flag of a transaction [`encore_postgres_begin`] begins. Of
/// each pair of flags, `READ_ONLY` and `READ_WRITE`, `DEFERRABLE` and
/// `NOT_DEFERRABLE`, at most one may be set; with neither, the database's
/// default applies.
pub const ENCORE_POSTGRES_TX_READ_ONLY: u32 = 1;
/// `READ WRITE`. A read access's transaction is read-only even so.
pub const ENCORE_POSTGRES_TX_READ_WRITE: u32 = 2;
/// `DEFERRABLE`.
pub const ENCORE_POSTGRES_TX_DEFERRABLE: u32 = 4;
/// `NOT DEFERRABLE`.
pub const ENCORE_POSTGRES_TX_NOT_DEFERRABLE: u32 = 8;

/// The options `isolation` (an `ENCORE_POSTGRES_ISOLATION_*` constant) and
/// `flags` (`ENCORE_POSTGRES_TX_*` flags) give a transaction.
fn tx_options(isolation: c_int, flags: u32) -> Result<TransactionOptions, String> {
    let isolation = match isolation {
        ENCORE_POSTGRES_ISOLATION_DEFAULT => None,
        ENCORE_POSTGRES_ISOLATION_READ_COMMITTED => Some(IsolationLevel::ReadCommitted),
        ENCORE_POSTGRES_ISOLATION_REPEATABLE_READ => Some(IsolationLevel::RepeatableRead),
        ENCORE_POSTGRES_ISOLATION_SERIALIZABLE => Some(IsolationLevel::Serializable),
        _ => return Err(format!("unknown isolation level {isolation}")),
    };
    let known = ENCORE_POSTGRES_TX_READ_ONLY
        | ENCORE_POSTGRES_TX_READ_WRITE
        | ENCORE_POSTGRES_TX_DEFERRABLE
        | ENCORE_POSTGRES_TX_NOT_DEFERRABLE;
    if flags & !known != 0 {
        return Err(format!("unknown transaction flags {flags:#x}"));
    }
    let pair = |yes: u32, no: u32, what: &str| match (flags & yes != 0, flags & no != 0) {
        (true, true) => Err(format!("a transaction cannot be both {what}")),
        (true, false) => Ok(Some(true)),
        (false, true) => Ok(Some(false)),
        (false, false) => Ok(None),
    };
    Ok(TransactionOptions {
        isolation,
        read_only: pair(
            ENCORE_POSTGRES_TX_READ_ONLY,
            ENCORE_POSTGRES_TX_READ_WRITE,
            "read-only and read-write",
        )?,
        deferrable: pair(
            ENCORE_POSTGRES_TX_DEFERRABLE,
            ENCORE_POSTGRES_TX_NOT_DEFERRABLE,
            "deferrable and not",
        )?,
    })
}

/// What runs on a database's pool is for a handle that reads and writes. The
/// module docs describe what each access does.
pub const ENCORE_POSTGRES_ACCESS_READ_WRITE: c_int = 0;
/// For a handle that only reads, from a read replica if the database has a
/// read-only pool on one.
pub const ENCORE_POSTGRES_ACCESS_READ: c_int = 1;
/// For a handle that only reads, from the primary.
pub const ENCORE_POSTGRES_ACCESS_READ_PRIMARY: c_int = 2;
/// For an admin handle on the primary.
pub const ENCORE_POSTGRES_ACCESS_ADMIN: c_int = 3;

/// The [`Access`] an `ENCORE_POSTGRES_ACCESS_*` constant names, setting
/// `out_err` if it is none of them.
pub(super) unsafe fn access_of(access: c_int, out_err: *mut *mut c_char) -> Option<Access> {
    match access {
        ENCORE_POSTGRES_ACCESS_READ_WRITE => Some(Access::ReadWrite),
        ENCORE_POSTGRES_ACCESS_READ => Some(Access::Read),
        ENCORE_POSTGRES_ACCESS_READ_PRIMARY => Some(Access::ReadPrimary),
        ENCORE_POSTGRES_ACCESS_ADMIN => Some(Access::Admin),
        _ => {
            set_err(out_err, format!("encore: unknown access {access}"));
            None
        }
    }
}

/// At most this many rows go in a batch of [`encore_postgres_rows_next`], and
/// a batch ends early once it holds this many bytes.
const BATCH_ROWS: usize = 256;
const BATCH_BYTES: usize = 64 * 1024;

/// Opaque handle to a database's connection pool. Thread-safe.
pub struct EncorePostgresDb {
    pub(super) pool: Arc<Pool>,
    pub(super) handle: tokio::runtime::Handle,
}

/// A transaction, shared with the statements run in it.
type SharedTx = Arc<tokio::sync::Mutex<TxState>>;

struct TxState {
    /// `None` once committed, rolled back or freed.
    tx: Option<Transaction>,
    /// The rows of the statements run in it, which it closes when it ends:
    /// what ends it runs on its connection after them, so would wait for
    /// them to be read.
    rows: Vec<Weak<RowsSlot>>,
}

impl TxState {
    /// Closes the transaction's open rows, and takes it, to end it.
    async fn end(&mut self) -> Option<Transaction> {
        for rows in self.rows.drain(..) {
            if let Some(rows) = rows.upgrade() {
                // Waits for a batch being read, then drops the stream: what
                // is left of its result is discarded as it arrives.
                rows.lock().await.take();
            }
        }
        self.tx.take()
    }
}

/// The stream of a query's rows, shared with the transaction it runs in, if
/// any, which closes it when it ends: `None` once closed.
type RowsSlot = tokio::sync::Mutex<Option<Pin<Box<RowStream>>>>;

/// The failure of reading rows a transaction closed when it ended.
fn rows_closed() -> Failure {
    Failure::Other("the transaction has ended, closing its rows".into())
}

/// Opaque handle to an open transaction. Its calls run one at a time.
pub struct EncorePostgresTx {
    tx: SharedTx,
    pool: Arc<Pool>,
    handle: tokio::runtime::Handle,
}

/// Opaque handle that cancels the blocking call it is passed to. Safe to
/// cancel from any thread while that call runs.
pub struct EncorePostgresCancel {
    token: CancellationToken,
}

/// Opaque handle to a prepared statement, holding the connection it was
/// prepared on until it runs. Consumed by [`encore_postgres_query`] and
/// [`encore_postgres_exec`].
pub struct EncorePostgresStmt {
    inner: StmtInner,
    handle: tokio::runtime::Handle,
}

struct StmtInner {
    client: StmtClient,
    statement: Statement,
    /// The query it was prepared for, to prepare it again.
    query: String,
    span: QuerySpan,
    pool: Arc<Pool>,
}

/// The connection a statement runs on. Mostly a pooled one, so not boxed:
/// the statement it is in is.
#[allow(clippy::large_enum_variant)]
enum StmtClient {
    Pooled(PooledClient),
    Tx(SharedTx),
}

/// Opaque handle to the rows of a running query. Holds a pooled connection
/// until the last row is read, so that the server is never asked to cancel a
/// statement on a connection already running someone else's. Its calls run
/// one at a time.
pub struct EncorePostgresRows {
    inner: Option<RowsInner>,
    handle: tokio::runtime::Handle,
}

struct RowsInner {
    first_batch: bool,
    stream: Arc<RowsSlot>,
    cancel: CancelToken,
    client: Option<PooledClient>,
    pool: Arc<Pool>,
    ncols: usize,
}

/// A parameter the host encoded: written to the wire as it is.
#[derive(Debug)]
struct RawParam {
    format: Format,
    value: Option<Vec<u8>>,
}

impl ToSql for RawParam {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match &self.value {
            None => Ok(IsNull::Yes),
            Some(value) => {
                out.extend_from_slice(value);
                Ok(IsNull::No)
            }
        }
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    to_sql_checked!();

    fn encode_format(&self, _ty: &Type) -> Format {
        self.format
    }
}

/// Why a call failed.
enum Failure {
    /// The server's error, encoded, and its message.
    Server(Vec<u8>, String),
    Unavailable(String),
    Canceled,
    Other(String),
}

impl From<Error> for Failure {
    fn from(err: Error) -> Self {
        match err {
            Error::DB(err) => Failure::from(err),
            Error::Closed => Failure::Unavailable("the connection is closed".into()),
            Error::ConnectTimeout => {
                Failure::Unavailable("timed out waiting for a connection".into())
            }
            Error::TestData(why) => Failure::Unavailable(why),
        }
    }
}

impl From<tokio_postgres::Error> for Failure {
    fn from(err: tokio_postgres::Error) -> Self {
        if let Some(db) = err.as_db_error() {
            return Failure::Server(wire::server_error(db), err.to_string());
        }
        let io = std::error::Error::source(&err).is_some_and(|e| e.is::<std::io::Error>());
        if err.is_connection_failure() || io {
            Failure::Unavailable(err.to_string())
        } else {
            Failure::Other(err.to_string())
        }
    }
}

/// Writes `failure` to the out parameters, returning its status.
unsafe fn fail(
    failure: Failure,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
) -> c_int {
    match failure {
        Failure::Server(encoded, message) => {
            if !out_server_err.is_null() {
                *out_server_err = buf_from_vec(encoded);
            }
            set_err(out_err, message);
            ENCORE_POSTGRES_SERVER_ERROR
        }
        Failure::Unavailable(message) => {
            set_err(out_err, format!("encore: database unavailable: {message}"));
            ENCORE_POSTGRES_UNAVAILABLE
        }
        Failure::Canceled => {
            set_err(out_err, "encore: canceled");
            ENCORE_POSTGRES_CANCELED
        }
        Failure::Other(message) => {
            set_err(out_err, format!("encore: {message}"));
            ENCORE_ERR
        }
    }
}

/// The token of the cancel handle `cancel`, if not NULL.
unsafe fn cancel_token(cancel: *mut EncorePostgresCancel) -> Option<CancellationToken> {
    cancel.as_ref().map(|c| c.token.clone())
}

/// `fut`, or `None` once `token` is cancelled. For waits that involve no
/// statement on the server, which are safe to abandon.
async fn until_cancelled<F: Future>(
    token: &Option<CancellationToken>,
    fut: F,
) -> Option<F::Output> {
    match token {
        None => Some(fut.await),
        Some(token) => tokio::select! {
            biased;
            out = fut => Some(out),
            () = token.cancelled() => None,
        },
    }
}

/// `fut`, a statement running on the connection `cancel` came from. Once
/// `token` is cancelled, the server is asked to cancel it, and `fut` still
/// runs to its end: the statement fails, if the server cancels it in time.
async fn server_cancellable<F: Future>(
    token: &Option<CancellationToken>,
    pool: &Pool,
    cancel: &CancelToken,
    fut: F,
) -> F::Output {
    let Some(token) = token else {
        return fut.await;
    };
    tokio::pin!(fut);
    tokio::select! {
        biased;
        out = &mut fut => return out,
        () = token.cancelled() => {}
    }
    let (out, ()) = tokio::join!(fut, pool.cancel_query(cancel));
    out
}

/// Open a handle to the named database's connection pool, which every handle
/// to the database shares. It connects on first use. Release the handle with
/// [`encore_postgres_close`]. NULL with `out_err` set on failure.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be a valid C string.
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_open(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out_err: *mut *mut c_char,
) -> *mut EncorePostgresDb {
    let Some(rt) = runtime_ref(rt, out_err) else {
        return std::ptr::null_mut();
    };
    let Some(name) = cstr(name, out_err, "database name") else {
        return std::ptr::null_mut();
    };
    let db = rt.rt().postgres().database(&EncoreName::from(name));
    match db.pool() {
        Ok(pool) => Box::into_raw(Box::new(EncorePostgresDb {
            pool: Arc::new(pool),
            handle: rt.handle().clone(),
        })),
        Err(err) => {
            set_err(out_err, format!("encore: database {name}: {err:#}"));
            std::ptr::null_mut()
        }
    }
}

/// Free a database handle. Its pool is the database's, and stays open for
/// the other handles to it. Passing NULL is a no-op.
///
/// # Safety
/// `db` must be a handle returned by [`encore_postgres_open`], not already
/// freed, and not in use by another call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_close(db: *mut EncorePostgresDb) {
    if !db.is_null() {
        drop(Box::from_raw(db));
    }
}

/// A new cancel handle. Free it with [`encore_postgres_cancel_free`], once no
/// call it was passed to is running.
#[unsafe(no_mangle)]
pub extern "C" fn encore_postgres_cancel_new() -> *mut EncorePostgresCancel {
    Box::into_raw(Box::new(EncorePostgresCancel {
        token: CancellationToken::new(),
    }))
}

/// Cancel the call `cancel` was passed to, as the module docs describe.
///
/// # Safety
/// `cancel` must be a handle returned by [`encore_postgres_cancel_new`] and
/// not freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_cancel(cancel: *mut EncorePostgresCancel) {
    if let Some(c) = cancel.as_ref() {
        c.token.cancel();
    }
}

/// Free a cancel handle. Passing NULL is a no-op.
///
/// # Safety
/// `cancel` must be a handle returned by [`encore_postgres_cancel_new`], not
/// already freed, and not passed to a running call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_cancel_free(cancel: *mut EncorePostgresCancel) {
    if !cancel.is_null() {
        drop(Box::from_raw(cancel));
    }
}

/// Where a statement is prepared: a connection of a database's pool, for an
/// access, or a transaction's.
enum Target {
    Pool {
        pool: Arc<Pool>,
        access: Access,
        cx: opentelemetry::Context,
    },
    Tx {
        shared: SharedTx,
        pool: Arc<Pool>,
    },
}

/// The target `db` or `tx` names (exactly one of them not NULL), and the
/// runtime its calls run on; `None` with `out_err` set otherwise.
unsafe fn target(
    db: *mut EncorePostgresDb,
    tx: *mut EncorePostgresTx,
    access: c_int,
    parent: *const u8,
    out_err: *mut *mut c_char,
) -> Option<(Target, tokio::runtime::Handle)> {
    match (db.as_ref(), tx.as_ref()) {
        (Some(db), None) => {
            let access = access_of(access, out_err)?;
            Some((
                Target::Pool {
                    pool: db.pool.clone(),
                    access,
                    cx: parent_context(parent),
                },
                db.handle.clone(),
            ))
        }
        (None, Some(tx)) => Some((
            Target::Tx {
                shared: tx.tx.clone(),
                pool: tx.pool.clone(),
            },
            tx.handle.clone(),
        )),
        _ => {
            set_err(out_err, "encore: exactly one of db and tx must be given");
            None
        }
    }
}

/// The query of `query_len` bytes at `query`, copied; `None` with `out_err`
/// set if it is not UTF-8.
unsafe fn query_string(
    query: *const u8,
    query_len: usize,
    out_err: *mut *mut c_char,
) -> Option<String> {
    match std::str::from_utf8(bytes(query, query_len)) {
        Ok(query) => Some(query.to_string()),
        Err(_) => {
            set_err(out_err, "encore: query is not UTF-8");
            None
        }
    }
}

/// Prepares `query` on a connection of `target`, starting its span: the
/// statement the connection keeps for it, if any (see
/// [`crate::postgres::Pool::client`]'s `prepare_cached`).
async fn prepare_stmt(
    target: Target,
    query: String,
    token: Option<CancellationToken>,
) -> Result<StmtInner, Failure> {
    match target {
        Target::Pool { pool, access, cx } => {
            async move {
                let span = pool.query_span(&query);
                let pool = match pool.with_access(access) {
                    Ok(pool) => Arc::new(pool),
                    Err(err) => {
                        span.fail(&err);
                        return Err(Failure::from(err));
                    }
                };
                let client = match until_cancelled(&token, pool.client()).await {
                    Some(Ok(client)) => client,
                    Some(Err(err)) => {
                        span.fail(&err);
                        return Err(Failure::from(err));
                    }
                    None => {
                        span.end(Some(&"canceled"));
                        return Err(Failure::Canceled);
                    }
                };
                let cancel = client.cancel_token();
                client.will_run(&query);
                let res =
                    server_cancellable(&token, &pool, &cancel, client.prepare_cached(&query)).await;
                match res {
                    Ok(statement) => Ok(StmtInner {
                        client: StmtClient::Pooled(client),
                        statement,
                        query,
                        span,
                        pool,
                    }),
                    Err(err) => {
                        let err = Error::DB(err);
                        span.fail(&err);
                        Err(Failure::from(err))
                    }
                }
            }
            .with_context(cx)
            .await
        }
        Target::Tx { shared, pool } => {
            let guard = shared.lock().await;
            let Some(t) = guard.tx.as_ref() else {
                return Err(Failure::Other("the transaction is closed".into()));
            };
            let span = t.query_span(&query);
            let cancel = t.client().cancel_token();
            t.will_run(&query);
            let res = server_cancellable(&token, &pool, &cancel, t.prepare_cached(&query)).await;
            drop(guard);
            match res {
                Ok(statement) => Ok(StmtInner {
                    client: StmtClient::Tx(shared),
                    statement,
                    query,
                    span,
                    pool,
                }),
                Err(err) => {
                    let err = Error::DB(err);
                    span.fail(&err);
                    Err(Failure::from(err))
                }
            }
        }
    }
}

/// Prepare `query` on a connection of the pool `db`, or of the transaction
/// `tx` (exactly one of them not NULL), and describe it: on success writes
/// the statement to `*out_stmt` and its description to `*out_desc`. The
/// statement's query span starts here, a child of `parent` (the 25-byte span
/// context, or NULL), or of the transaction's span.
///
/// On `db`, the connection is one for `access`, an `ENCORE_POSTGRES_ACCESS_*`
/// constant (see the module docs). `tx` ignores it: the transaction runs as
/// it was begun.
///
/// A connection keeps the statements prepared on it, so preparing a query
/// it ran before costs no round trip.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions. `query` must point to `query_len` readable
/// bytes; the out pointers must be writable, as `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_prepare(
    db: *mut EncorePostgresDb,
    tx: *mut EncorePostgresTx,
    access: c_int,
    parent: *const u8,
    cancel: *mut EncorePostgresCancel,
    query: *const u8,
    query_len: usize,
    out_stmt: *mut *mut EncorePostgresStmt,
    out_desc: *mut EncoreBuf,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        if out_stmt.is_null() || out_desc.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        let Some(query) = query_string(query, query_len, out_err) else {
            return ENCORE_ERR;
        };
        let Some((target, handle)) = target(db, tx, access, parent, out_err) else {
            return ENCORE_ERR;
        };
        let token = cancel_token(cancel);
        let h = handle.clone();
        complete(
            &handle,
            done,
            out_err,
            prepare_stmt(target, query, token),
            move |res| match res {
                Ok(inner) => {
                    *out_desc = buf_from_vec(wire::description(&inner.statement));
                    *out_stmt = Box::into_raw(Box::new(EncorePostgresStmt { inner, handle: h }));
                    ENCORE_OK
                }
                Err(failure) => fail(failure, out_server_err, out_err),
            },
        )
    })
}

/// The statement was prepared, and not run: its parameters are not of the
/// types the call said. See [`encore_postgres_run`].
pub const ENCORE_POSTGRES_DESCRIBED: c_int = 4;

/// What [`encore_postgres_run`] did.
enum Outcome {
    /// Prepared the statement, without running it.
    Described(StmtInner),
    /// Ran it, discarding its rows: the number of rows it affected.
    Affected(u64),
    /// Ran it: its description, its first batch of rows, and the rest of
    /// them, or once the batch is the last, the number of rows it affected.
    Rows {
        desc: Vec<u8>,
        batch: Vec<u8>,
        rest: Result<RowsInner, u64>,
    },
}

/// Prepare `query`, as [`encore_postgres_prepare`] does, and run it with
/// `params` at once, as [`encore_postgres_query`] (and then
/// [`encore_postgres_rows_next`]) or, if `exec`, [`encore_postgres_exec`]
/// do: one call, where those are two or three.
///
/// `params` must be encoded for parameters of the types `param_oids` (`nparams`
/// of them) names, as a description of the query from before says, and
/// `params_known` set. If the statement's parameters are of those types, it
/// runs, and the call returns [`ENCORE_OK`] with, for a query, its
/// description in `*out_desc`, its first batch of rows in `*out_batch`, and
/// `*out_done` and `*out_rows_affected` set as `encore_postgres_rows_next`
/// sets them; `*out_rows` holds the rows to read on, or NULL if the batch is
/// the last. For `exec`, `*out_rows_affected` holds the number of rows it
/// affected.
///
/// Otherwise, or without `params_known`, it returns
/// [`ENCORE_POSTGRES_DESCRIBED`] with the prepared statement in `*out_stmt`
/// and its description in `*out_desc`: encode the parameters for it and run
/// it with `encore_postgres_query` or `encore_postgres_exec`, or free it.
///
/// Should a statement the connection kept prove stale, as when a migration
/// changed a table it reads, it is prepared again and run once more, if its
/// parameters are still of the types `params` is encoded for; the returned
/// description is the new one.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions, and [`encore_postgres_prepare`]'s.
/// `param_oids` must point to `nparams` readable values, and `params` to
/// `params_len` readable bytes; the out pointers must be writable, as `done`
/// says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_run(
    db: *mut EncorePostgresDb,
    tx: *mut EncorePostgresTx,
    access: c_int,
    parent: *const u8,
    cancel: *mut EncorePostgresCancel,
    query: *const u8,
    query_len: usize,
    params_known: bool,
    param_oids: *const u32,
    nparams: usize,
    params: *const u8,
    params_len: usize,
    exec: bool,
    out_stmt: *mut *mut EncorePostgresStmt,
    out_desc: *mut EncoreBuf,
    out_rows: *mut *mut EncorePostgresRows,
    out_batch: *mut EncoreBuf,
    out_done: *mut bool,
    out_rows_affected: *mut u64,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        if [
            out_stmt.is_null(),
            out_desc.is_null(),
            out_rows.is_null(),
            out_batch.is_null(),
            out_done.is_null(),
            out_rows_affected.is_null(),
        ]
        .contains(&true)
        {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        let Some(query) = query_string(query, query_len, out_err) else {
            return ENCORE_ERR;
        };
        // Unknown types leave the parameters to encode once described.
        let params = if params_known {
            let Some(params) = decode_params(params, params_len, out_err) else {
                return ENCORE_ERR;
            };
            params
        } else {
            Vec::new()
        };
        let expected: Option<Vec<u32>> = params_known.then(|| {
            if nparams == 0 || param_oids.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(param_oids, nparams).to_vec()
            }
        });
        let Some((target, handle)) = target(db, tx, access, parent, out_err) else {
            return ENCORE_ERR;
        };
        let token = cancel_token(cancel);
        let fut = async move {
            let inner = prepare_stmt(target, query, token.clone()).await?;
            let types_match = expected.is_some_and(|oids| {
                let params = inner.statement.params();
                params.len() == oids.len() && params.iter().zip(&oids).all(|(t, o)| t.oid() == *o)
            });
            if !types_match {
                return Ok(Outcome::Described(inner));
            }
            if exec {
                return exec_stmt(inner, params, token).await.map(Outcome::Affected);
            }
            let (mut rows, _, statement) = run(inner, params, token.clone(), true, true).await?;
            let desc = wire::description(&statement);
            let (batch, done) = next_batch(&mut rows, &token).await?;
            let rest = match done {
                // Drops the rows, which returns the connection to the pool.
                Some(rows_affected) => Err(rows_affected),
                None => Ok(rows),
            };
            Ok(Outcome::Rows { desc, batch, rest })
        };
        let h = handle.clone();
        complete(&handle, done, out_err, fut, move |res| {
            *out_stmt = std::ptr::null_mut();
            *out_rows = std::ptr::null_mut();
            *out_desc = EncoreBuf::empty();
            *out_batch = EncoreBuf::empty();
            *out_done = false;
            *out_rows_affected = 0;
            match res {
                Ok(Outcome::Described(inner)) => {
                    *out_desc = buf_from_vec(wire::description(&inner.statement));
                    *out_stmt = Box::into_raw(Box::new(EncorePostgresStmt { inner, handle: h }));
                    ENCORE_POSTGRES_DESCRIBED
                }
                Ok(Outcome::Affected(n)) => {
                    *out_done = true;
                    *out_rows_affected = n;
                    ENCORE_OK
                }
                Ok(Outcome::Rows { desc, batch, rest }) => {
                    *out_desc = buf_from_vec(desc);
                    *out_batch = buf_from_vec(batch);
                    match rest {
                        Ok(rows) => {
                            *out_rows = Box::into_raw(Box::new(EncorePostgresRows {
                                inner: Some(rows),
                                handle: h,
                            }));
                        }
                        Err(rows_affected) => {
                            *out_done = true;
                            *out_rows_affected = rows_affected;
                        }
                    }
                    ENCORE_OK
                }
                Err(failure) => fail(failure, out_server_err, out_err),
            }
        })
    })
}

/// Free a statement without running it, as when its parameters could not be
/// encoded. Its span ends, failed with `reason` (a C string, or NULL for
/// none). Passing NULL is a no-op.
///
/// # Safety
/// `stmt` must be a handle returned by [`encore_postgres_prepare`] and not
/// already consumed. `reason` must be NULL or a valid C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_stmt_free(
    stmt: *mut EncorePostgresStmt,
    reason: *const c_char,
) {
    if stmt.is_null() {
        return;
    }
    let stmt = Box::from_raw(stmt);
    let reason = (!reason.is_null()).then(|| {
        std::ffi::CStr::from_ptr(reason)
            .to_string_lossy()
            .into_owned()
    });
    stmt.inner.span.end(reason.as_ref());
}

/// Run `inner`'s statement with `params`, ending its span with the result
/// when `end_span`, and returning the statement it ran. With `retry_stale`,
/// a statement the connection kept that proves stale is prepared again and
/// run once more, if its parameters are still of the same types: for a
/// caller that decodes the rows by the statement returned, not the one it
/// was described before. Only on a pooled connection: in a transaction the
/// failure has aborted it.
async fn run(
    inner: StmtInner,
    params: Vec<RawParam>,
    token: Option<CancellationToken>,
    end_span: bool,
    retry_stale: bool,
) -> Result<(RowsInner, Option<QuerySpan>, Statement), Failure> {
    let StmtInner {
        client,
        mut statement,
        query,
        span,
        pool,
    } = inner;
    let res = match client {
        StmtClient::Pooled(client) => {
            let cancel = client.cancel_token();
            let mut res = server_cancellable(
                &token,
                &pool,
                &cancel,
                client.query_raw(&statement, params.iter()),
            )
            .await;
            if let Err(err) = &res
                && client.statement_failed(err)
                && retry_stale
                && let Ok(fresh) = client.prepare_cached(&query).await
                && fresh.params() == statement.params()
            {
                statement = fresh;
                res = server_cancellable(
                    &token,
                    &pool,
                    &cancel,
                    client.query_raw(&statement, params.iter()),
                )
                .await;
                if let Err(err) = &res {
                    client.statement_failed(err);
                }
            }
            res.map(|stream| {
                (
                    Arc::new(RowsSlot::new(Some(Box::pin(stream)))),
                    cancel,
                    Some(client),
                )
            })
        }
        StmtClient::Tx(shared) => {
            let mut guard = shared.lock().await;
            let Some(t) = guard.tx.as_ref() else {
                let failure = Failure::Other("the transaction is closed".into());
                span.end(Some(&"the transaction is closed"));
                return Err(failure);
            };
            let cancel = t.client().cancel_token();
            let res = server_cancellable(
                &token,
                &pool,
                &cancel,
                t.client().query_raw(&statement, params.iter()),
            )
            .await;
            if let Err(err) = &res {
                t.statement_failed(err);
            }
            res.map(|stream| {
                let stream = Arc::new(RowsSlot::new(Some(Box::pin(stream))));
                guard.rows.retain(|rows| rows.strong_count() > 0);
                guard.rows.push(Arc::downgrade(&stream));
                (stream, cancel, None)
            })
        }
    };
    match res {
        Ok((stream, cancel, client)) => {
            let span = if end_span {
                span.end(None::<&Error>);
                None
            } else {
                Some(span)
            };
            let ncols = statement.columns().len();
            Ok((
                RowsInner {
                    first_batch: true,
                    stream,
                    cancel,
                    client,
                    pool,
                    ncols,
                },
                span,
                statement,
            ))
        }
        Err(err) => {
            let err = Error::DB(err);
            span.fail(&err);
            Err(Failure::from(err))
        }
    }
}

/// Run a prepared statement with `params`, encoded as the module docs
/// describe, and write its rows to `*out_rows`. Consumes `stmt`, whatever the
/// result. The statement's span ends once it has started.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions. `stmt` must be a handle returned by
/// [`encore_postgres_prepare`] and not already consumed; `params` must point
/// to `params_len` readable bytes; the out pointers must be writable, as
/// `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_query(
    stmt: *mut EncorePostgresStmt,
    cancel: *mut EncorePostgresCancel,
    params: *const u8,
    params_len: usize,
    out_rows: *mut *mut EncorePostgresRows,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        if stmt.is_null() || out_rows.is_null() {
            set_err(out_err, "encore: stmt and out_rows must not be null");
            return ENCORE_ERR;
        }
        let stmt = Box::from_raw(stmt);
        let Some(params) = decode_params(params, params_len, out_err) else {
            return ENCORE_ERR;
        };
        let token = cancel_token(cancel);
        let handle = stmt.handle.clone();
        let h = handle.clone();
        // The caller decodes the rows by the description it was given.
        complete(
            &handle,
            done,
            out_err,
            run(stmt.inner, params, token, true, false),
            move |res| match res {
                Ok((inner, _, _)) => {
                    *out_rows = Box::into_raw(Box::new(EncorePostgresRows {
                        inner: Some(inner),
                        handle: h,
                    }));
                    ENCORE_OK
                }
                Err(failure) => fail(failure, out_server_err, out_err),
            },
        )
    })
}

/// Run `inner`'s statement with `params`, reading its rows to their end, and
/// return the number of rows it affected. Its span ends once it has
/// finished.
async fn exec_stmt(
    inner: StmtInner,
    params: Vec<RawParam>,
    token: Option<CancellationToken>,
) -> Result<u64, Failure> {
    // Its rows are discarded, so a statement prepared again may run.
    let (rows, span, _) = run(inner, params, token.clone(), false, true).await?;
    let span = span.expect("run keeps the span");
    let mut slot = rows.stream.lock().await;
    let Some(stream) = slot.as_mut() else {
        span.end(Some(&"the transaction has ended"));
        return Err(rows_closed());
    };
    loop {
        let next = server_cancellable(&token, &rows.pool, &rows.cancel, stream.next()).await;
        match next {
            Some(Ok(_)) => {}
            Some(Err(err)) => {
                let err = Error::DB(err);
                span.fail(&err);
                return Err(Failure::from(err));
            }
            None => break,
        }
    }
    span.end(None::<&Error>);
    Ok(stream.rows_affected().unwrap_or(0))
}

/// Run a prepared statement with `params`, discarding any rows, and write the
/// number of rows it affected to `*out_rows_affected`. Consumes `stmt`,
/// whatever the result. The statement's span ends once it has finished.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// As [`encore_postgres_query`]; `out_rows_affected` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_exec(
    stmt: *mut EncorePostgresStmt,
    cancel: *mut EncorePostgresCancel,
    params: *const u8,
    params_len: usize,
    out_rows_affected: *mut u64,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        if stmt.is_null() || out_rows_affected.is_null() {
            set_err(
                out_err,
                "encore: stmt and out_rows_affected must not be null",
            );
            return ENCORE_ERR;
        }
        let stmt = Box::from_raw(stmt);
        let Some(params) = decode_params(params, params_len, out_err) else {
            return ENCORE_ERR;
        };
        let token = cancel_token(cancel);
        let handle = stmt.handle.clone();
        complete(
            &handle,
            done,
            out_err,
            exec_stmt(stmt.inner, params, token),
            move |res| match res {
                Ok(n) => {
                    *out_rows_affected = n;
                    ENCORE_OK
                }
                Err(failure) => fail(failure, out_server_err, out_err),
            },
        )
    })
}

/// Decode `params`, or set `out_err`.
unsafe fn decode_params(
    params: *const u8,
    params_len: usize,
    out_err: *mut *mut c_char,
) -> Option<Vec<RawParam>> {
    let params = wire::params(bytes(params, params_len));
    if params.is_none() {
        set_err(out_err, "encore: malformed parameters");
    }
    params
}

/// Read the next batch of rows into `*out_batch`, encoded as the module docs
/// describe. Once the last row has been read, sets `*out_done` and
/// `*out_rows_affected`, and returns the connection to the pool; a batch can
/// hold rows and be the last.
///
/// The rows of a statement run in a transaction are closed when it ends:
/// reading them on fails.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions. `rows` must be a handle returned by
/// [`encore_postgres_query`] or [`encore_postgres_run`] and not freed; the
/// out pointers must be writable, as `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_rows_next(
    rows: *mut EncorePostgresRows,
    cancel: *mut EncorePostgresCancel,
    out_batch: *mut EncoreBuf,
    out_done: *mut bool,
    out_rows_affected: *mut u64,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(r) = rows.as_mut() else {
            set_err(out_err, "encore: rows must not be null");
            return ENCORE_ERR;
        };
        if out_batch.is_null() || out_done.is_null() || out_rows_affected.is_null() {
            set_err(out_err, "encore: out pointers must not be null");
            return ENCORE_ERR;
        }
        *out_done = false;
        *out_rows_affected = 0;
        let Some(mut inner) = r.inner.take() else {
            *out_done = true;
            return ENCORE_OK;
        };
        let token = cancel_token(cancel);
        let fut = async move {
            let res = next_batch(&mut inner, &token).await;
            (inner, res)
        };
        let handle = r.handle.clone();
        complete(&handle, done, out_err, fut, move |(mut inner, res)| {
            match res {
                Ok((batch, done)) => {
                    *out_batch = buf_from_vec(batch);
                    if let Some(rows_affected) = done {
                        *out_done = true;
                        *out_rows_affected = rows_affected;
                        inner.client = None;
                        drop(inner);
                    } else {
                        // The rows' calls run one at a time: nothing else
                        // has them meanwhile.
                        (*rows).inner = Some(inner);
                    }
                    ENCORE_OK
                }
                Err(failure) => fail(failure, out_server_err, out_err),
            }
        })
    })
}

/// The next batch of `inner`'s rows, encoded, and once it is the last, the
/// number of rows the statement affected.
async fn next_batch(
    inner: &mut RowsInner,
    token: &Option<CancellationToken>,
) -> Result<(Vec<u8>, Option<u64>), Failure> {
    let mut slot = inner.stream.lock().await;
    let Some(stream) = slot.as_mut() else {
        return Err(rows_closed());
    };
    let mut batch = Vec::with_capacity(1024);
    batch.extend_from_slice(&0u32.to_le_bytes());
    let mut count = 0u32;
    let mut done = None;
    while (count as usize) < BATCH_ROWS && batch.len() < BATCH_BYTES {
        // Return the first rows as soon as the server pauses. Fill later
        // batches to avoid a call across the FFI for every network read.
        let next = if !inner.first_batch || count == 0 {
            server_cancellable(token, &inner.pool, &inner.cancel, stream.next()).await
        } else if let Some(next) = stream.next().now_or_never() {
            next
        } else {
            break;
        };
        match next {
            Some(Ok(row)) => {
                for i in 0..inner.ncols {
                    wire::value(&mut batch, row.col_buffer(i));
                }
                count += 1;
            }
            Some(Err(err)) => return Err(Failure::from(err)),
            None => {
                done = Some(stream.rows_affected().unwrap_or(0));
                break;
            }
        }
    }
    inner.first_batch = false;
    batch[..4].copy_from_slice(&count.to_le_bytes());
    Ok((batch, done))
}

/// How long rows freed before their end are read on, before the server is
/// asked to cancel their statement.
const DRAIN_BEFORE_CANCEL: std::time::Duration = std::time::Duration::from_millis(100);

/// Free rows, read to their end or not. Does not block.
///
/// Rows freed before their end hold their pooled connection until the server
/// has finished the statement: the rest are read and discarded, and if that
/// takes long, the server is asked to cancel it. So the connection returns to
/// the pool idle. Rows of a transaction's statement are dropped: what runs
/// next in the transaction waits for the statement to finish.
///
/// Passing NULL is a no-op.
///
/// # Safety
/// `rows` must be a handle returned by [`encore_postgres_query`], not already
/// freed, and not in use by another call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_rows_free(rows: *mut EncorePostgresRows) {
    if rows.is_null() {
        return;
    }
    let rows = Box::from_raw(rows);
    let Some(RowsInner {
        stream,
        cancel,
        client: Some(client),
        pool,
        ..
    }) = rows.inner
    else {
        return;
    };
    // Rows on a pooled connection are theirs alone.
    let Some(mut stream) = stream.try_lock().ok().and_then(|mut s| s.take()) else {
        return;
    };
    rows.handle.spawn(async move {
        let drain = async { while let Some(Ok(_)) = stream.next().await {} };
        tokio::pin!(drain);
        if tokio::time::timeout(DRAIN_BEFORE_CANCEL, &mut drain)
            .await
            .is_err()
        {
            tokio::join!(drain, pool.cancel_query(&cancel));
        }
        drop(client);
    });
}

/// Begin a transaction on a connection of its own from `db`'s pool, for
/// `access` (an `ENCORE_POSTGRES_ACCESS_*` constant: a read one's transaction
/// is read-only), and write it to `*out_tx`. `isolation` (an
/// `ENCORE_POSTGRES_ISOLATION_*` constant) and `flags` (`ENCORE_POSTGRES_TX_*`
/// flags) say how it runs. Its span is a child of `parent`, and parents the
/// queries run in it. End it with [`encore_postgres_commit`] or
/// [`encore_postgres_rollback`]; freeing it with [`encore_postgres_tx_free`]
/// otherwise rolls it back.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions. `out_tx` must be writable, as `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_begin(
    db: *mut EncorePostgresDb,
    access: c_int,
    isolation: c_int,
    flags: u32,
    parent: *const u8,
    cancel: *mut EncorePostgresCancel,
    out_tx: *mut *mut EncorePostgresTx,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(db) = db.as_ref() else {
            set_err(out_err, "encore: db must not be null");
            return ENCORE_ERR;
        };
        if out_tx.is_null() {
            set_err(out_err, "encore: out_tx must not be null");
            return ENCORE_ERR;
        }
        let Some(access) = access_of(access, out_err) else {
            return ENCORE_ERR;
        };
        let options = match tx_options(isolation, flags) {
            Ok(options) => options,
            Err(err) => {
                set_err(out_err, format!("encore: {err}"));
                return ENCORE_ERR;
            }
        };
        let pool = db.pool.clone();
        let token = cancel_token(cancel);
        let cx = parent_context(parent);
        let fut = async move {
            let pool = Arc::new(pool.with_access(access)?);
            match until_cancelled(&token, pool.begin_with_options(&options)).await {
                Some(Ok(tx)) => Ok((tx, pool)),
                Some(Err(err)) => Err(Failure::from(err)),
                None => Err(Failure::Canceled),
            }
        }
        .with_context(cx);
        let handle = db.handle.clone();
        let h = handle.clone();
        complete(&handle, done, out_err, fut, move |res| match res {
            Ok((tx, pool)) => {
                *out_tx = Box::into_raw(Box::new(EncorePostgresTx {
                    tx: Arc::new(tokio::sync::Mutex::new(TxState {
                        tx: Some(tx),
                        rows: Vec::new(),
                    })),
                    pool,
                    handle: h,
                }));
                ENCORE_OK
            }
            Err(failure) => fail(failure, out_server_err, out_err),
        })
    })
}

/// Commit the transaction and free its handle, whatever the result. Its rows
/// not read to their end are closed first, discarding the rest: the commit
/// does not wait for them to be read.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// See module-level conventions. `tx` must be a handle returned by
/// [`encore_postgres_begin`] and not already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_commit(
    tx: *mut EncorePostgresTx,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    finish(tx, true, out_server_err, out_err, done)
}

/// Roll the transaction back and free its handle, whatever the result.
///
/// # Safety
/// As [`encore_postgres_commit`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_rollback(
    tx: *mut EncorePostgresTx,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    finish(tx, false, out_server_err, out_err, done)
}

unsafe fn finish(
    tx: *mut EncorePostgresTx,
    commit: bool,
    out_server_err: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        if tx.is_null() {
            set_err(out_err, "encore: tx must not be null");
            return ENCORE_ERR;
        }
        let tx = Box::from_raw(tx);
        let shared = tx.tx.clone();
        let fut = async move {
            let Some(t) = shared.lock().await.end().await else {
                return Err(Failure::Other("the transaction is closed".into()));
            };
            let res = if commit {
                t.commit().await
            } else {
                t.rollback().await
            };
            res.map_err(Failure::from)
        };
        complete(&tx.handle, done, out_err, fut, move |res| match res {
            Ok(()) => ENCORE_OK,
            Err(failure) => fail(failure, out_server_err, out_err),
        })
    })
}

/// Free a transaction handle, rolling the transaction back if it has not
/// ended, once its open rows are closed. Does not block. Statements prepared
/// in it and not yet run then fail as run in a closed transaction: they do not
/// keep it open. Passing NULL is a no-op.
///
/// # Safety
/// `tx` must be a handle returned by [`encore_postgres_begin`], not already
/// freed, and not in use by another call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_postgres_tx_free(tx: *mut EncorePostgresTx) {
    if tx.is_null() {
        return;
    }
    let tx = Box::from_raw(tx);
    // Dropping the transaction rolls it back, and returns its connection to
    // the pool. Taken from what its statements share, as they also hold it,
    // once its rows are closed.
    let shared = tx.tx.clone();
    tx.handle.spawn(async move {
        drop(shared.lock().await.end().await);
    });
}

/// The encodings of the module docs.
mod wire {
    use tokio_postgres::Statement;
    use tokio_postgres::error::DbError;
    use tokio_postgres::types::Format;

    use super::RawParam;

    fn put_str(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }

    pub(super) fn description(statement: &Statement) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(statement.params().len() as u32).to_le_bytes());
        for ty in statement.params() {
            out.extend_from_slice(&ty.oid().to_le_bytes());
        }
        out.extend_from_slice(&(statement.columns().len() as u32).to_le_bytes());
        for col in statement.columns() {
            put_str(&mut out, col.name());
            out.extend_from_slice(&col.type_().oid().to_le_bytes());
        }
        out
    }

    pub(super) fn value(out: &mut Vec<u8>, value: Option<&[u8]>) {
        match value {
            None => out.extend_from_slice(&(-1i32).to_le_bytes()),
            Some(v) => {
                out.extend_from_slice(&(v.len() as i32).to_le_bytes());
                out.extend_from_slice(v);
            }
        }
    }

    pub(super) fn server_error(err: &DbError) -> Vec<u8> {
        let mut out = Vec::new();
        for s in [
            err.severity(),
            err.code().code(),
            err.message(),
            err.detail().unwrap_or_default(),
            err.hint().unwrap_or_default(),
            err.schema().unwrap_or_default(),
            err.table().unwrap_or_default(),
            err.column().unwrap_or_default(),
            err.datatype().unwrap_or_default(),
            err.constraint().unwrap_or_default(),
        ] {
            put_str(&mut out, s);
        }
        out
    }

    /// The parameters encoded in `b`; `None` if malformed.
    pub(super) fn params(mut b: &[u8]) -> Option<Vec<RawParam>> {
        let count = take_u32(&mut b)?;
        let mut params = Vec::with_capacity((count as usize).min(1 << 16));
        for _ in 0..count {
            let (&tag, rest) = b.split_first()?;
            b = rest;
            let format = match tag {
                0 => {
                    params.push(RawParam {
                        format: Format::Binary,
                        value: None,
                    });
                    continue;
                }
                1 => Format::Binary,
                2 => Format::Text,
                _ => return None,
            };
            let len = take_u32(&mut b)? as usize;
            if b.len() < len {
                return None;
            }
            let (value, rest) = b.split_at(len);
            b = rest;
            params.push(RawParam {
                format,
                value: Some(value.to_vec()),
            });
        }
        b.is_empty().then_some(params)
    }

    fn take_u32(b: &mut &[u8]) -> Option<u32> {
        let (head, rest) = b.split_first_chunk::<4>()?;
        *b = rest;
        Some(u32::from_le_bytes(*head))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn param(tag: u8, value: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend_from_slice(&(value.len() as u32).to_le_bytes());
        out.extend_from_slice(value);
        out
    }

    #[test]
    fn params_decode_each_kind() {
        let mut b = 3u32.to_le_bytes().to_vec();
        b.push(0);
        b.extend(param(1, &[0, 0, 0, 7]));
        b.extend(param(2, b"happy"));
        let params = wire::params(&b).expect("well-formed");
        assert_eq!(params.len(), 3);
        assert!(params[0].value.is_none());
        assert!(matches!(params[1].format, Format::Binary));
        assert_eq!(params[1].value.as_deref(), Some(&[0, 0, 0, 7][..]));
        assert!(matches!(params[2].format, Format::Text));
        assert_eq!(params[2].value.as_deref(), Some(&b"happy"[..]));
    }

    #[test]
    fn malformed_params_are_rejected() {
        let mut short = 1u32.to_le_bytes().to_vec();
        short.extend(&param(1, b"abcd")[..7]);
        let mut trailing = 0u32.to_le_bytes().to_vec();
        trailing.push(0);
        let mut bad_tag = 1u32.to_le_bytes().to_vec();
        bad_tag.push(9);
        for b in [&b""[..], &[1, 0][..], &short, &trailing, &bad_tag] {
            assert!(wire::params(b).is_none(), "{b:?}");
        }
    }

    #[test]
    fn tx_options_follow_isolation_and_flags() {
        let options = tx_options(ENCORE_POSTGRES_ISOLATION_DEFAULT, 0).expect("valid");
        assert_eq!(options, TransactionOptions::default());

        let options = tx_options(
            ENCORE_POSTGRES_ISOLATION_SERIALIZABLE,
            ENCORE_POSTGRES_TX_READ_ONLY | ENCORE_POSTGRES_TX_DEFERRABLE,
        )
        .expect("valid");
        assert_eq!(
            options.begin_statement(),
            "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE"
        );

        let options = tx_options(
            ENCORE_POSTGRES_ISOLATION_READ_COMMITTED,
            ENCORE_POSTGRES_TX_READ_WRITE | ENCORE_POSTGRES_TX_NOT_DEFERRABLE,
        )
        .expect("valid");
        assert_eq!(
            options.begin_statement(),
            "BEGIN ISOLATION LEVEL READ COMMITTED READ WRITE NOT DEFERRABLE"
        );
        assert_eq!(
            tx_options(ENCORE_POSTGRES_ISOLATION_REPEATABLE_READ, 0)
                .expect("valid")
                .isolation,
            Some(IsolationLevel::RepeatableRead)
        );
    }

    #[test]
    fn bad_tx_options_are_rejected() {
        for (isolation, flags) in [
            (4, 0),
            (-1, 0),
            (0, 16),
            (
                0,
                ENCORE_POSTGRES_TX_READ_ONLY | ENCORE_POSTGRES_TX_READ_WRITE,
            ),
            (
                0,
                ENCORE_POSTGRES_TX_DEFERRABLE | ENCORE_POSTGRES_TX_NOT_DEFERRABLE,
            ),
        ] {
            assert!(
                tx_options(isolation, flags).is_err(),
                "{isolation} {flags:#x}"
            );
        }
    }

    #[test]
    fn values_encode_null_and_bytes() {
        let mut out = Vec::new();
        wire::value(&mut out, None);
        wire::value(&mut out, Some(b"ab"));
        wire::value(&mut out, Some(b""));
        let mut want = (-1i32).to_le_bytes().to_vec();
        want.extend(2i32.to_le_bytes());
        want.extend(b"ab");
        want.extend(0i32.to_le_bytes());
        assert_eq!(out, want);
    }
}
