use std::collections::HashMap;
use std::fmt::Write;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Poll;
use std::time::Instant;

use tokio::sync::Notify;

use crate::resource_lifecycle::{Lifecycle, Resource};
use bb8::{ErrorSink, PooledConnection, RunError};
use futures_util::{FutureExt as _, StreamExt, stream::Peekable};

use tokio_postgres::types::BorrowToSql;

use opentelemetry::metrics::{Histogram, MeterProvider as _};
use opentelemetry::trace::{Span as _, SpanKind, Status, TraceContextExt as _, Tracer as _};
use opentelemetry::{Context, KeyValue};

use crate::names::EncoreName;
use crate::postgres;
use crate::postgres::val::{self, RowValue};
use crate::telemetry::metrics::DURATION_BOUNDARIES;
use crate::telemetry::semconv::{attr, metric, value};
use crate::telemetry::{self, Span, Tracer, result_status};

use super::transaction::{Transaction, TransactionOptions, TxConn};

/// What database operations are recorded with: the tracer of their spans,
/// and the histogram of their durations.
#[derive(Clone)]
pub(crate) struct Instruments {
    tracer: Tracer,
    /// None records no durations.
    durations: Option<Histogram<f64>>,
}

impl Instruments {
    /// Spans in `telemetry`; durations through `meters`, in the same
    /// instrumentation scope, recording none without.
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

/// Spans only.
impl From<telemetry::Pipeline> for Instruments {
    fn from(telemetry: telemetry::Pipeline) -> Self {
        Instruments::new(&telemetry, None)
    }
}

/// What a handle to a database may do, which decides the connections its
/// statements run on: see [`Pool::with_access`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// An unqualified database operation. Prefer write, then admin, then read.
    Implicit,
    /// Read and write, on the primary: a write handle.
    ReadWrite,
    /// Read only, from a read replica if the database has a read-only pool
    /// on one.
    Read,
    /// Read only, from the primary.
    ReadPrimary,
    /// Schema administration on the primary.
    Admin,
}

impl Access {
    /// Whether what has this access connects through the database's
    /// read-only pool, when its runtime config has one: `on_primary` is
    /// whether that pool connects to the primary. See [`Pool::with_access`].
    pub(crate) fn uses_read_only_pool(self, on_primary: bool) -> bool {
        match self {
            Access::Implicit | Access::ReadWrite | Access::Admin => false,
            Access::Read => true,
            Access::ReadPrimary => on_primary,
        }
    }
}

/// Capabilities resolved once for the hosted service. Legacy databases
/// have a single unrestricted login with no declared access levels.
#[derive(Clone, Copy, Default)]
pub(super) enum Capabilities {
    #[default]
    Legacy,
    Configured {
        write: bool,
        admin: bool,
    },
}

impl Capabilities {
    pub(super) fn allows(self, access: Access) -> bool {
        match (self, access) {
            (Self::Configured { admin, .. }, Access::Admin) => admin,
            (Self::Configured { write, admin }, Access::ReadWrite) => write || admin,
            _ => true,
        }
    }

    pub(super) fn read_only(self, access: Access) -> bool {
        matches!(access, Access::Read | Access::ReadPrimary)
            || (access == Access::Implicit && !self.allows(Access::ReadWrite))
    }
}

/// A database's connection pool, or a handle to it for one [`Access`]
/// ([`Pool::with_access`]). Cloning one is cheap: the clones share the pool.
#[derive(Clone)]
pub struct Pool {
    pool: Resource<bb8::Pool<Connector>>,
    lifecycle: Lifecycle,
    instruments: Instruments,
    /// The database name (`db.namespace`).
    namespace: String,
    /// Woken by every failed connect, when the pool doesn't retry them. See
    /// [`Pool::get`].
    connect_failed: Option<Arc<Notify>>,
    /// The most connections the pool holds.
    max_size: u32,
    /// What the pool's connections are made with, to cancel their queries.
    tls: postgres_rustls::MakeTlsConnector,
    /// Whether the connections this handle takes are made read-only: their
    /// statements and transactions refuse writes.
    read_only: bool,
    /// The database's read-only pool, if its runtime config has one.
    read_only_pool: Option<Arc<LazyPool>>,
    capabilities: Capabilities,
    primary_reader: Option<Arc<LazyPool>>,
    admin: Option<Arc<LazyPool>>,
    /// The role the pool's sessions act as, which its connection config sets
    /// at startup: a reset sets it again (see [`Conn::reset_session`]).
    /// `None`: the one they log in as. Kept here rather than on each
    /// connection, which the enums holding one would grow by.
    session_role: Option<Arc<str>>,
    /// In a service of a test session: where the pools of the tests' own
    /// instances of the database are, which what is done for a test runs on
    /// ([`Pool::for_test`]). `None` anywhere else, and on those pools.
    route: Option<Route>,
    /// How many times a connection was switched between read-only and
    /// read-write, for the tests to count the round trips.
    #[cfg(test)]
    pub(crate) mode_switches: Arc<std::sync::atomic::AtomicUsize>,
}

/// The pools of the tests' own instances of one database.
#[derive(Clone)]
pub(crate) struct Route {
    pub(crate) pools: Arc<postgres::manager::TestPools>,
    /// The database, by its declared name.
    pub(crate) database: EncoreName,
}

/// A pool built on first use and shared by handles with the same access.
struct LazyPool {
    config: postgres::manager::AccessPoolConfig,
    name: String,
    instruments: Instruments,
    lifecycle: Lifecycle,
    pool: std::sync::Mutex<Option<Pool>>,
}

impl LazyPool {
    /// The pool, made the first time.
    fn get(&self) -> Result<Pool, Error> {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pool) = &*pool {
            return Ok(pool.clone());
        }
        let config = &self.config;
        let built = Pool::build(
            &self.name,
            config.config.clone(),
            config.tls.clone(),
            config.pool.clone(),
            self.instruments.clone(),
            self.lifecycle.clone(),
        )
        .map_err(|_| Error::Closed)?;
        *pool = Some(built.clone());
        Ok(built)
    }
}

/// The connection manager, telling whoever is waiting when a connect fails.
pub(crate) struct Connector {
    config: tokio_postgres::Config,
    tls: postgres_rustls::MakeTlsConnector,
    lifecycle: Lifecycle,
    connect_failed: Option<Arc<Notify>>,
    /// The pool's statement epoch, which its connections share: see
    /// [`Conn::prepare_cached`].
    epoch: Arc<AtomicU64>,
}

/// A connection checked out within this long of its last checkout is taken
/// to still work, without a round trip to check it, as pgx's pool does. One
/// the server closed meanwhile is dropped all the same: see
/// [`Connector::has_broken`](bb8::ManageConnection::has_broken).
const CHECK_IDLE_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// The longest the pool keeps a connection, which is bb8's default.
const MAX_LIFETIME: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// How much sooner than [`MAX_LIFETIME`] a connection may be retired: see
/// [`lifetime`].
const LIFETIME_SPREAD: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// How long a connection made now is kept, where `random` is a number in
/// `0..1` drawn for it: somewhere in the last [`LIFETIME_SPREAD`] of
/// [`MAX_LIFETIME`]. Connections made together, as a pool's are after a
/// deploy, would otherwise all be replaced at the same moment, and again
/// every [`MAX_LIFETIME`] after.
fn lifetime(random: f64) -> std::time::Duration {
    // `clamp` keeps a NaN, and a duration cannot be multiplied by one.
    let random = if random.is_nan() {
        0.0
    } else {
        random.clamp(0.0, 1.0)
    };
    MAX_LIFETIME - LIFETIME_SPREAD.mul_f64(random)
}

/// The most statements a connection keeps prepared, as pgx's default.
const STATEMENT_CACHE_SIZE: usize = 512;

/// A connection of a pool, and the mode its session is in.
pub(crate) struct Conn {
    client: tokio_postgres::Client,
    /// When it was last checked out, and the statements prepared on it.
    /// Boxed, as connections move in and out of the pool.
    kept: Box<Kept>,
    /// Whether the session's transactions are read-only by default
    /// (`default_transaction_read_only`). Not known after a switch that did
    /// not finish, or a statement that may have changed the setting itself
    /// (see [`Conn::will_run`]).
    ///
    /// A session is taken to start read-write, the server's default. Besides
    /// the switches [`Conn::set_read_only`] makes, a statement is looked at
    /// only for what [`may_change_session`] spots, so SQL that changes the
    /// setting some other way (a function that sets it) goes unnoticed, and
    /// lifts a read handle's read-only mode for the rest of its own checkout
    /// either way. On a pool every access shares, a read handle refuses
    /// mistaken writes; refusing untrusted code's is the read-only pool's role.
    read_only: Mode,
    /// Whether a statement may have changed the session's settings or role
    /// (see [`Conn::will_run`]): the next checkout resets them, so one
    /// borrower's `SET` or `set_config` never reaches the next. Only the
    /// statements sent are seen: a function that changes a session setting,
    /// as `SELECT set_tenant($1)` may, goes unnoticed and its setting stays.
    session_changed: std::sync::atomic::AtomicBool,
    /// Whether a reset of the session failed, leaving it in a state no
    /// borrower may have: the pool drops it rather than take it back
    /// ([`bb8::ManageConnection::has_broken`]), so the next checkout gets a
    /// new connection instead of trying the same reset again.
    reset_failed: std::sync::atomic::AtomicBool,
}

/// What a [`Conn`] keeps of its use.
struct Kept {
    /// When the connection was made or last checked out.
    checked_out: Instant,
    /// When the pool stops taking the connection back: see [`lifetime`].
    retire_at: Instant,
    /// The statements prepared on the connection: see [`Conn::prepare_cached`].
    statements: std::sync::Mutex<StatementCache>,
    /// The pool's statement epoch: see [`Conn::prepare_cached`].
    epoch: Arc<AtomicU64>,
}

/// A session's access mode, as far as it is known: an `Option<bool>` the
/// connection's borrowers can forget through a shared reference.
struct Mode(std::sync::atomic::AtomicU8);

impl Mode {
    const UNKNOWN: u8 = 0;
    const READ_WRITE: u8 = 1;
    const READ_ONLY: u8 = 2;

    fn new(read_only: Option<bool>) -> Self {
        let mode = Mode(Default::default());
        mode.set(read_only);
        mode
    }

    fn get(&self) -> Option<bool> {
        match self.0.load(std::sync::atomic::Ordering::Relaxed) {
            Self::READ_WRITE => Some(false),
            Self::READ_ONLY => Some(true),
            _ => None,
        }
    }

    fn set(&self, read_only: Option<bool>) {
        let mode = match read_only {
            None => Self::UNKNOWN,
            Some(false) => Self::READ_WRITE,
            Some(true) => Self::READ_ONLY,
        };
        self.0.store(mode, std::sync::atomic::Ordering::Relaxed);
    }
}

impl std::ops::Deref for Conn {
    type Target = tokio_postgres::Client;

    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

/// What switches a session to read-only, and back. The setting rather than
/// `SET SESSION CHARACTERISTICS AS TRANSACTION`, which sets the same: a
/// transaction pooler tracks a `SET` of a named parameter for its client, and
/// applies it to each server connection the client gets, where it forwards
/// `SET SESSION CHARACTERISTICS` to whichever one it is on (PgDog, the infra
/// proxy, does).
const SET_READ_ONLY: &str = "SET default_transaction_read_only = on";
const SET_READ_WRITE: &str = "SET default_transaction_read_only = off";

impl Conn {
    /// Makes the session read-only, or read-write, unless it already is:
    /// a round trip only when the mode changes. Reports whether it did.
    async fn set_read_only(&mut self, read_only: bool) -> Result<bool, tokio_postgres::Error> {
        if self.read_only.get() == Some(read_only) {
            return Ok(false);
        }
        self.read_only.set(None);
        let set = if read_only {
            SET_READ_ONLY
        } else {
            SET_READ_WRITE
        };
        self.client.batch_execute(set).await?;
        self.read_only.set(Some(read_only));
        Ok(true)
    }

    /// Notes that `statement` is about to run on the connection: if it may
    /// change the session's settings, the next checkout resets them, and sets
    /// the access mode again rather than trust the one it was left in. What
    /// may change what the connection's prepared statements mean forgets
    /// them: see [`Self::prepare_cached`].
    pub(crate) fn will_run(&self, statement: &str) {
        let effects = postgres::query_effects(statement);
        if effects.session {
            self.read_only.set(None);
            self.session_changed
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if effects.schema {
            self.kept.epoch.fetch_add(1, Ordering::Relaxed);
        } else if effects.session || effects.statements {
            self.statements().clear();
        }
    }

    fn statements(&self) -> std::sync::MutexGuard<'_, StatementCache> {
        self.kept
            .statements
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// `query` prepared on the connection: the statement prepared for it
    /// before, if the connection keeps it, and otherwise prepared now, a round
    /// trip, and kept, up to [`STATEMENT_CACHE_SIZE`] of them.
    ///
    /// What may change what a kept statement means forgets it: on this
    /// connection, a statement that changes the session's settings (its
    /// `search_path`), or drops its prepared statements (`DISCARD`,
    /// `DEALLOCATE`), and the reset of a session one changed; on every
    /// connection of the pool, a schema change made through it (`CREATE`,
    /// `ALTER`, `DROP`). One made elsewhere, as by a migration, is noticed
    /// when a kept statement fails for it: see [`Self::statement_failed`].
    pub(crate) async fn prepare_cached(
        &self,
        query: &str,
    ) -> Result<tokio_postgres::Statement, tokio_postgres::Error> {
        let epoch = self.kept.epoch.load(Ordering::Relaxed);
        if let Some(statement) = self.statements().get(query, epoch) {
            return Ok(statement);
        }
        let statement = self.client.prepare(query).await?;
        let evicted = self
            .statements()
            .insert(query.to_string(), statement.clone(), epoch);
        // Dropping a statement closes it on the server: outside the lock.
        drop(evicted);
        Ok(statement)
    }

    /// Notes that running `query`'s kept statement failed with `err`, and
    /// reports whether that is because the statement is stale: the schema
    /// changed under it ("cached plan must not change result type"), or the
    /// server no longer has it. Every connection of the pool then forgets
    /// its statements, so the next run prepares the query again.
    pub(crate) fn statement_failed(&self, err: &tokio_postgres::Error) -> bool {
        let stale = is_stale_statement(err);
        if stale {
            self.kept.epoch.fetch_add(1, Ordering::Relaxed);
        }
        stale
    }

    /// Runs `query`, asking for its result columns of the types
    /// [`RowValue`] decodes in binary and for the rest in the server's text
    /// form, which [`Row::values`] gives as strings. The statement is
    /// prepared as [`Self::prepare_cached`] describes, so when the connection
    /// keeps it, running it is the only round trip.
    ///
    /// With `retry_stale`, a kept statement that proves stale is prepared
    /// again and run once more: not in a transaction, which its failure has
    /// aborted.
    pub(crate) async fn query_rows<P, I>(
        &self,
        query: &str,
        params: I,
        retry_stale: bool,
    ) -> Result<tokio_postgres::RowStream, tokio_postgres::Error>
    where
        P: BorrowToSql,
        I: IntoIterator<Item = P>,
        I::IntoIter: ExactSizeIterator,
    {
        // Kept, to run again.
        let params: Vec<P> = params.into_iter().collect();
        let run = |statement: tokio_postgres::Statement| {
            let params = params.iter().map(|p| p.borrow_to_sql());
            async move {
                match val::result_formats(statement.columns()) {
                    None => self.client.query_raw(&statement, params).await,
                    Some(formats) => {
                        self.client
                            .query_raw_with_formats(&statement, params, &formats)
                            .await
                    }
                }
            }
        };
        self.run_cached(query, retry_stale, run).await
    }

    /// Runs `query`'s statement with `run`, prepared as
    /// [`Self::prepare_cached`] describes. With `retry_stale`, a kept
    /// statement that proves stale is prepared again and run once more: not
    /// in a transaction, which its failure has aborted.
    pub(crate) async fn run_cached<T, F, Fut>(
        &self,
        query: &str,
        retry_stale: bool,
        run: F,
    ) -> Result<T, tokio_postgres::Error>
    where
        F: Fn(tokio_postgres::Statement) -> Fut,
        Fut: std::future::Future<Output = Result<T, tokio_postgres::Error>>,
    {
        let res = run(self.prepare_cached(query).await?).await;
        match res {
            Err(err) if self.statement_failed(&err) && retry_stale => {
                let res = run(self.prepare_cached(query).await?).await;
                if let Err(err) = &res {
                    self.statement_failed(err);
                }
                res
            }
            res => res,
        }
    }

    /// Resets the settings and role a borrower may have changed to the ones
    /// the session started with, unless none may have changed: two round
    /// trips only then. Not `DISCARD ALL`, which a transaction pooler such as
    /// PgDog, the infra proxy, would have drop the prepared statements it
    /// keeps on the server connection without knowing.
    ///
    /// The statements are sent one at a time, and `role`, the one the
    /// session started with if not its login role (see [`Pool`]'s
    /// `session_role`), is set again rather than reset: PgDog before 0.1.64
    /// closed the connection of a client that sent `RESET ALL` in a batch
    /// with another `SET` or `RESET`, and its `RESET ROLE` went back to the
    /// login role rather than the one the session started with.
    async fn reset_session(&mut self, role: Option<&str>) -> Result<(), tokio_postgres::Error> {
        if !self
            .session_changed
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return Ok(());
        }
        self.read_only.set(None);
        // `RESET ALL` leaves the role alone.
        let role = match role {
            Some(role) => format!("SET ROLE {}", quote_ident(role)),
            None => "RESET ROLE".to_string(),
        };
        let reset = async {
            self.client.batch_execute("RESET ALL").await?;
            self.client.batch_execute(&role).await
        };
        if let Err(err) = reset.await {
            self.reset_failed
                .store(true, std::sync::atomic::Ordering::Relaxed);
            return Err(err);
        }
        self.session_changed
            .store(false, std::sync::atomic::Ordering::Relaxed);
        // Statements prepared under the changed settings (`search_path`).
        self.statements().clear();
        Ok(())
    }
}

/// `ident` quoted as an SQL identifier.
fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Whether running a statement that failed with `err` failed because the
/// statement prepared for it is stale: the schema changed under it, or the
/// server no longer has it.
fn is_stale_statement(err: &tokio_postgres::Error) -> bool {
    use tokio_postgres::error::SqlState;
    let Some(db) = err.as_db_error() else {
        return false;
    };
    *db.code() == SqlState::INVALID_SQL_STATEMENT_NAME
        || (*db.code() == SqlState::FEATURE_NOT_SUPPORTED
            && db
                .message()
                .contains("cached plan must not change result type"))
}

/// The statements a connection keeps prepared, by query, forgetting the
/// least recently used beyond [`STATEMENT_CACHE_SIZE`]. Kept for one epoch
/// of the pool's: a pool's connections forget theirs when it changes.
#[derive(Default)]
pub(crate) struct StatementCache {
    statements: HashMap<String, (tokio_postgres::Statement, u64)>,
    /// Counts uses, for the least recently used.
    clock: u64,
    epoch: u64,
}

impl StatementCache {
    fn get(&mut self, query: &str, epoch: u64) -> Option<tokio_postgres::Statement> {
        if self.epoch != epoch {
            return None;
        }
        self.clock += 1;
        let (statement, used) = self.statements.get_mut(query)?;
        *used = self.clock;
        Some(statement.clone())
    }

    /// Keeps `statement` for `query`, returning what it no longer keeps.
    fn insert(
        &mut self,
        query: String,
        statement: tokio_postgres::Statement,
        epoch: u64,
    ) -> Vec<tokio_postgres::Statement> {
        let mut evicted = Vec::new();
        if self.epoch != epoch {
            evicted.extend(self.statements.drain().map(|(_, (s, _))| s));
            self.epoch = epoch;
        }
        if self.statements.len() >= STATEMENT_CACHE_SIZE && !self.statements.contains_key(&query) {
            let oldest = self
                .statements
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(query, _)| query.clone());
            evicted.extend(
                oldest
                    .and_then(|query| self.statements.remove(&query))
                    .map(|(s, _)| s),
            );
        }
        self.clock += 1;
        evicted.extend(
            self.statements
                .insert(query, (statement, self.clock))
                .map(|(s, _)| s),
        );
        evicted
    }

    fn clear(&mut self) {
        self.statements.clear();
    }
}

/// What a statement may change, as [`effects`] tells.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Effects {
    /// The session's settings or role.
    session: bool,
    /// The schema: what the connections' prepared statements mean.
    schema: bool,
    /// The connection's prepared statements themselves.
    statements: bool,
}

/// What `statement` may change. Not a parser: a statement's first word is
/// all it looks at, and one that does not tokenize may change anything.
///
/// - The session's settings or role, its `default_transaction_read_only`
///   among them: one of its statements is a `SET`, `RESET` or `DISCARD` (of
///   any setting: `SET SESSION CHARACTERISTICS`, `RESET ALL` and `DISCARD
///   ALL` change it too), or it calls `set_config`. `SET LOCAL` and a
///   transaction-local `set_config` count too, costing their connection's
///   next checkout a reset it would not need.
/// - The schema: one is a `CREATE`, `ALTER` or `DROP`.
/// - The connection's prepared statements: one is a `DEALLOCATE`.
pub(super) fn effects(statement: &str) -> Effects {
    use super::lexer::{self, Token};
    let is = |text: &str, words: &[&str]| words.iter().any(|w| w.eq_ignore_ascii_case(text));
    let mut effects = Effects::default();
    let mut first = true;
    for token in lexer::tokens(statement) {
        let Some((token, text)) = token else {
            return Effects {
                session: true,
                schema: true,
                statements: true,
            };
        };
        match token {
            Token::Space => {}
            Token::Semicolon => first = true,
            Token::Word if first => {
                first = false;
                if is(text, &["SET", "RESET", "DISCARD", "set_config"]) {
                    effects.session = true;
                } else if is(text, &["CREATE", "ALTER", "DROP"]) {
                    effects.schema = true;
                } else if is(text, &["DEALLOCATE"]) {
                    effects.statements = true;
                }
            }
            Token::Word if text.eq_ignore_ascii_case("set_config") => effects.session = true,
            _ => first = false,
        }
    }
    effects
}

/// Whether `statement` may change the session's settings or role: see
/// [`effects`].
#[cfg(test)]
fn may_change_session(statement: &str) -> bool {
    effects(statement).session
}

impl bb8::ManageConnection for Connector {
    type Connection = Conn;
    type Error = tokio_postgres::Error;

    async fn connect(&self) -> Result<Self::Connection, Self::Error> {
        let token = self.lifecycle.token();
        let result = tokio::select! {
            biased;
            _ = token.cancelled() => Err(tokio_postgres::Error::__private_api_timeout()),
            result = self.config.connect(self.tls.clone()) => result,
        }
        .map(|(client, connection)| {
            // A call writes its own request, on its own thread, rather than
            // wait for one of the runtime's to wake and do it.
            let connection = connection.driven_by(&client);
            self.lifecycle.spawn(async move {
                let _ = connection.await;
            });
            Conn {
                client,
                kept: Box::new(Kept {
                    checked_out: Instant::now(),
                    retire_at: Instant::now() + lifetime(rand::random()),
                    statements: Default::default(),
                    epoch: self.epoch.clone(),
                }),
                read_only: Mode::new(Some(false)),
                session_changed: Default::default(),
                reset_failed: Default::default(),
            }
        });
        if let (Err(_), Some(failed)) = (&result, &self.connect_failed) {
            failed.notify_waiters();
        }
        result
    }

    /// Checks a connection with a round trip only if it was not checked out
    /// in the last [`CHECK_IDLE_AFTER`].
    async fn is_valid(&self, conn: &mut Self::Connection) -> Result<(), Self::Error> {
        if conn.kept.checked_out.elapsed() >= CHECK_IDLE_AFTER {
            conn.simple_query("").await?;
        }
        conn.kept.checked_out = Instant::now();
        Ok(())
    }

    /// Whether the pool drops a connection handed back to it instead of
    /// keeping it: one that no longer works, and one past its own
    /// [`lifetime`], which the pool then replaces. One that is idle at that
    /// point goes with its next use, or to the pool's reaper at
    /// [`MAX_LIFETIME`].
    fn has_broken(&self, conn: &mut Self::Connection) -> bool {
        self.lifecycle.is_closed()
            || conn.is_closed()
            || conn.reset_failed.load(std::sync::atomic::Ordering::Relaxed)
            || Instant::now() >= conn.kept.retire_at
    }
}

impl Pool {
    /// Whether `other` hands out the same connections.
    #[cfg(test)]
    pub(crate) fn is(&self, other: &Pool) -> bool {
        self.pool.is(&other.pool)
    }

    #[cfg(test)]
    pub(crate) fn new<DB: postgres::Database>(
        db: &DB,
        instruments: impl Into<Instruments>,
    ) -> anyhow::Result<Self> {
        Self::new_managed(db, instruments, Lifecycle::new())
    }

    /// The pool of `db`: read-write, with the database's read-only pool, if
    /// it has one, for [`Self::with_access`] to hand read handles. That one is
    /// made when one first needs it.
    pub(crate) fn new_managed<DB: postgres::Database>(
        db: &DB,
        instruments: impl Into<Instruments>,
        lifecycle: Lifecycle,
    ) -> anyhow::Result<Self> {
        let instruments = instruments.into();
        let name = db.name().to_string();
        let pool = Self::build(
            &name,
            db.config()?.clone(),
            db.tls()?.clone(),
            db.pool_config()?,
            instruments.clone(),
            lifecycle.clone(),
        )?;
        let read_only_pool = db.read_only_pool().cloned().map(|cfg| pool.lazy(cfg));
        Ok(Self {
            read_only_pool,
            ..pool
        })
    }

    fn lazy(&self, config: postgres::manager::AccessPoolConfig) -> Arc<LazyPool> {
        Arc::new(LazyPool {
            config,
            name: self.namespace.clone(),
            instruments: self.instruments.clone(),
            lifecycle: self.lifecycle.clone(),
            pool: std::sync::Mutex::new(None),
        })
    }

    pub(super) fn with_primary_roles(
        mut self,
        capabilities: Capabilities,
        reader: Option<postgres::manager::AccessPoolConfig>,
        admin: Option<postgres::manager::AccessPoolConfig>,
    ) -> Self {
        self.capabilities = capabilities;
        self.read_only = capabilities.read_only(Access::Implicit);
        self.primary_reader = reader.map(|cfg| self.lazy(cfg));
        self.admin = admin.map(|cfg| self.lazy(cfg));
        self
    }

    fn build(
        name: &str,
        config: tokio_postgres::Config,
        tls: postgres_rustls::MakeTlsConnector,
        pool_cfg: postgres::manager::PoolConfig,
        instruments: Instruments,
        lifecycle: Lifecycle,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(!lifecycle.is_closed(), "SQL manager is shut down");
        let connect_failed = (!pool_cfg.retry_connects).then(|| Arc::new(Notify::new()));
        let mgr = Connector {
            config,
            tls: tls.clone(),
            lifecycle: lifecycle.clone(),
            connect_failed: connect_failed.clone(),
            epoch: Default::default(),
        };

        let max_size = if pool_cfg.max_conns > 0 {
            pool_cfg.max_conns
        } else {
            30
        };
        let mut pool = bb8::Pool::builder()
            .error_sink(Box::new(RustLoggerSink {
                db_name: name.to_string(),
                lifecycle: lifecycle.clone(),
            }))
            .max_lifetime(Some(MAX_LIFETIME))
            .max_size(max_size);

        if pool_cfg.min_conns > 0 {
            pool = pool.min_idle(Some(pool_cfg.min_conns));
        }

        let pool = pool
            .retry_connection(pool_cfg.retry_connects)
            .build_unchecked(mgr);
        Ok(Self {
            pool: lifecycle.resource(pool),
            lifecycle,
            instruments,
            namespace: name.to_string(),
            connect_failed,
            max_size,
            tls,
            read_only: false,
            read_only_pool: None,
            capabilities: Capabilities::Legacy,
            primary_reader: None,
            admin: None,
            session_role: pool_cfg.session_role.clone(),
            route: None,
            #[cfg(test)]
            mode_switches: Default::default(),
        })
    }

    /// The pool, sending what is done for a test to the test's own instance
    /// of the database, by `route`.
    pub(crate) fn routed(mut self, route: Option<Route>) -> Self {
        self.route = route;
        self
    }

    /// The pool what is begun now runs on, when it is not this one: in a
    /// service of a test session, the pool of the instance of the database
    /// that is the test's the current context is of
    /// ([`current_test`](crate::test_data::current_test)), as a handle of
    /// this one's access. The first use of an instance asks the session for
    /// it, which makes it. `None` for work that is no test's, which runs on
    /// the session's own data: this pool.
    async fn for_test(&self) -> Result<Option<Pool>, Error> {
        let Some(route) = &self.route else {
            return Ok(None);
        };
        let Some(test) = crate::test_data::current_test() else {
            return Ok(None);
        };
        let pool = match route.pools.held(&route.database, &test) {
            Some(pool) => pool,
            None => {
                // Off the async workers: it blocks until the session answers.
                let (pools, database) = (route.pools.clone(), route.database.clone());
                let asked = test.clone();
                tokio::task::spawn_blocking(move || pools.pool(&database, &asked))
                    .await
                    .map_err(|err| anyhow::anyhow!("{err}"))
                    .and_then(|pool| pool)
                    .map_err(|err| {
                        Error::TestData(format!(
                            "database {}: the data of the test {test} is not available: {err:#}",
                            route.database
                        ))
                    })?
            }
        };
        Ok(Some(Pool {
            read_only: self.read_only,
            ..pool
        }))
    }

    /// Select a logical pool by startup role. Read handles still prefer a
    /// configured read target, subject to ReadPrimary. Without separate
    /// roles, handles share the primary pool and switch its read-only mode
    /// at checkout. Always call this on the database's base pool.
    pub fn with_access(&self, access: Access) -> Result<Pool, Error> {
        if !self.capabilities.allows(access) {
            return Err(Error::UnavailableAccess(format!(
                "database {} has no configured role for {access:?}",
                self.namespace
            )));
        }
        let selected = match access {
            Access::Implicit | Access::ReadWrite => None,
            Access::Admin => self.admin.as_ref(),
            Access::Read | Access::ReadPrimary => self
                .read_only_pool
                .as_ref()
                .filter(|pool| access.uses_read_only_pool(pool.config.on_primary))
                .or(self.primary_reader.as_ref()),
        };
        let mut pool = match selected {
            Some(pool) => pool.get()?.routed(self.route.clone()),
            None => self.clone(),
        };
        pool.read_only = self.capabilities.read_only(access);
        Ok(pool)
    }

    /// Whether the pool's connections are read-only, as a read handle's are:
    /// see [`Self::with_access`]. Its transactions are read-only whatever
    /// their options say.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Begins a transaction with `options`. See [`Self::begin_with`].
    pub async fn begin_with_options(
        &self,
        options: &TransactionOptions,
    ) -> Result<Transaction, Error> {
        self.begin_with(&options.begin_statement()).await
    }

    /// Asks the server to cancel what the connection `token` came from is
    /// running, on a connection of its own. Whatever is waiting for that
    /// query's result fails with `query_canceled`, if the server cancels it
    /// in time.
    pub async fn cancel_query(&self, token: &tokio_postgres::CancelToken) {
        if let Err(err) = token.cancel_query(self.tls.clone()).await {
            tracing::warn!(
                "database {}: failed to cancel a query: {err}",
                self.namespace
            );
        }
    }

    /// A connection from the pool, for an operation in `parent`. Waiting for
    /// a connection to be made, with none idle and room for one more, is a
    /// span of its own, under `parent`.
    async fn get(&self, parent: &Context) -> Result<PooledConn, RunError<tokio_postgres::Error>> {
        let get = self.get_pooled();
        tokio::pin!(get);
        // Most often a connection is idle, and there is nothing to wait for
        // nor to look into the pool for.
        if let Poll::Ready(result) = poll_once(get.as_mut()).await {
            return result;
        }
        let connects = self.pool.get().is_some_and(|pool| {
            let state = pool.state();
            state.idle_connections == 0 && state.connections < self.max_size
        });
        if !connects {
            return get.await;
        }
        let tracer = &self.instruments.tracer;
        let mut span = tracer
            .span_builder(format!("connect {}", self.namespace))
            .with_kind(SpanKind::Client)
            .with_attributes(base_attrs(&self.namespace))
            .start_with_context(tracer, parent);
        let result = get.await;
        if let Err(err) = &result {
            span.set_status(Status::error(match err {
                RunError::User(err) => err.to_string(),
                RunError::TimedOut => "timed out".to_string(),
            }));
        }
        span.end();
        result
    }

    /// A connection from the pool. A pool that retries its connects waits for
    /// one until its timeout. One that doesn't gives up when a connect fails,
    /// with that connect's error: bb8 itself never hands a failed connect to
    /// whoever was waiting for it, and would have them wait out the timeout.
    async fn get_pooled(&self) -> Result<PooledConn, RunError<tokio_postgres::Error>> {
        let pool = self.pool.get().ok_or(RunError::TimedOut)?;
        if self.lifecycle.is_closed() {
            return Err(RunError::TimedOut);
        }
        let checkout = async {
            let mut conn = self.checkout(&pool).await?;
            conn.reset_session(self.session_role.as_deref())
                .await
                .map_err(RunError::User)?;
            let switched = conn
                .set_read_only(self.read_only)
                .await
                .map_err(RunError::User)?;
            if switched {
                self.count_mode_switch();
            }
            Ok(conn)
        };
        tokio::pin!(checkout);
        // A connection that is idle and as it should be is had at once: only
        // a checkout that waits has a shutdown to wait with it.
        if let Poll::Ready(result) = poll_once(checkout.as_mut()).await {
            return result;
        }
        tokio::select! {
            biased;
            _ = self.lifecycle.cancelled() => Err(RunError::TimedOut),
            result = checkout => result,
        }
    }

    /// A connection from `pool`, in the mode it was left in. See
    /// [`Self::get_pooled`].
    async fn checkout(
        &self,
        pool: &bb8::Pool<Connector>,
    ) -> Result<PooledConn, RunError<tokio_postgres::Error>> {
        let Some(failed) = &self.connect_failed else {
            return pool.get_owned().await;
        };
        {
            // With a connection idle there is no connect to see fail.
            let get = pool.get_owned();
            tokio::pin!(get);
            if let Poll::Ready(conn) = poll_once(get.as_mut()).await {
                return conn;
            }
        }
        loop {
            let notified = failed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            tokio::select! {
                conn = pool.get_owned() => return conn,
                () = &mut notified => {
                    let conn = pool.dedicated_connection().await?;
                    let _ = pool.add(conn);
                }
            }
        }
    }

    #[cfg(test)]
    fn count_mode_switch(&self) {
        self.mode_switches
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    #[cfg(not(test))]
    fn count_mode_switch(&self) {}
}

/// Polls `fut` once, for what can be had without waiting.
async fn poll_once<F: std::future::Future>(mut fut: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(|cx| Poll::Ready(fut.as_mut().poll(cx))).await
}

#[derive(Debug, Clone)]
struct RustLoggerSink {
    lifecycle: Lifecycle,
    db_name: String,
}

impl ErrorSink<tokio_postgres::Error> for RustLoggerSink {
    fn sink(&self, err: tokio_postgres::Error) {
        if self.lifecycle.is_closed() {
            return;
        }
        tracing::error!("{}", pool_error_message(&self.db_name, &err));
    }

    fn boxed_clone(&self) -> Box<dyn ErrorSink<tokio_postgres::Error>> {
        Box::new(self.clone())
    }
}

/// What [`RustLoggerSink`] logs for `err`: its kind and the server's or the
/// connection's reason, which its `Display` already ends with, then whatever
/// that reason was caused by.
pub(super) fn pool_error_message(db_name: &str, err: &tokio_postgres::Error) -> String {
    let mut msg = format!("database {db_name}: connection pool error: {err}");
    let mut source = std::error::Error::source(err).and_then(std::error::Error::source);
    while let Some(cause) = source {
        let _ = write!(msg, "\n  caused by: {cause}");
        source = std::error::Error::source(cause);
    }
    msg
}

impl Pool {
    pub async fn query_raw<P, I>(&self, query: &str, params: I) -> Result<Cursor, Error>
    where
        P: BorrowToSql,
        I: IntoIterator<Item = P>,
        I::IntoIter: ExactSizeIterator,
    {
        match self.for_test().await? {
            Some(pool) => pool.query_raw_here(query, params).await,
            None => self.query_raw_here(query, params).await,
        }
    }

    /// [`Self::query_raw`], on this pool.
    async fn query_raw_here<P, I>(&self, query: &str, params: I) -> Result<Cursor, Error>
    where
        P: BorrowToSql,
        I: IntoIterator<Item = P>,
        I::IntoIter: ExactSizeIterator,
    {
        let mut op = start_query(
            &self.instruments,
            &self.namespace,
            &crate::test_data::current_context(),
            query,
        )
        .untimed();
        let result = async {
            let cx = Context::new().with_remote_span_context(op.span.span_context().clone());
            let conn = self.get(&cx).await.map_err(|e| match e {
                RunError::User(err) => Error::DB(err),
                RunError::TimedOut if self.lifecycle.is_closed() => Error::Closed,
                RunError::TimedOut => Error::ConnectTimeout,
            })?;
            op.time();
            conn.will_run(query);
            conn.query_rows(query, params, true)
                .await
                .map_err(Error::from)
        }
        .await;
        op.end(&result);

        Ok(Cursor::new(result?))
    }

    pub async fn acquire(&self) -> Result<Connection, tokio_postgres::Error> {
        match self.for_test().await {
            Ok(Some(pool)) => pool.acquire_here().await,
            Ok(None) => self.acquire_here().await,
            Err(err) => {
                // This error's type has no room for why.
                tracing::error!("{err}");
                Err(tokio_postgres::Error::__private_api_timeout())
            }
        }
    }

    /// [`Self::acquire`], on this pool.
    async fn acquire_here(&self) -> Result<Connection, tokio_postgres::Error> {
        let conn = self
            .get(&crate::test_data::current_context())
            .await
            .map_err(|e| match e {
                RunError::User(err) => err,
                RunError::TimedOut => tokio_postgres::Error::__private_api_timeout(),
            })?;
        Ok(Connection {
            conn: Arc::new(tokio::sync::RwLock::new(Some(conn))),
            instruments: self.instruments.clone(),
            namespace: self.namespace.clone(),
            read_only: self.read_only,
        })
    }

    /// A connection from the pool, for a caller that runs its own statements
    /// on it. Returned to the pool when dropped. Pair with [`Self::query_span`]
    /// to trace them.
    pub async fn client(&self) -> Result<PooledClient, Error> {
        match self.for_test().await? {
            Some(pool) => pool.client_here().await,
            None => self.client_here().await,
        }
    }

    /// [`Self::client`], on this pool.
    async fn client_here(&self) -> Result<PooledClient, Error> {
        let conn = self
            .get(&crate::test_data::current_context())
            .await
            .map_err(|e| match e {
                RunError::User(err) => Error::DB(err),
                RunError::TimedOut if self.lifecycle.is_closed() => Error::Closed,
                RunError::TimedOut => Error::ConnectTimeout,
            })?;
        Ok(PooledClient(conn))
    }

    /// Starts the trace span of a query the caller runs itself.
    pub fn query_span(&self, query: &str) -> QuerySpan {
        QuerySpan::new(start_query(
            &self.instruments,
            &self.namespace,
            &crate::test_data::current_context(),
            query,
        ))
    }

    /// Begins a transaction, whose span becomes the parent of every query run
    /// inside it.
    ///
    /// The span starts before the connection is acquired, so pool-wait time is
    /// attributed to the transaction and a pool timeout still produces a span
    /// (rather than nothing at all).
    pub async fn begin(&self) -> Result<Transaction, Error> {
        self.begin_with("BEGIN").await
    }

    /// [`Self::begin`], with the statement that starts the transaction: `BEGIN`
    /// or `START TRANSACTION` and its options (`BEGIN ISOLATION LEVEL
    /// SERIALIZABLE READ ONLY`), and nothing after them. On a read-only handle
    /// the transaction is read-only, whatever the options say.
    pub async fn begin_with(&self, statement: &str) -> Result<Transaction, Error> {
        match self.for_test().await? {
            Some(pool) => pool.begin_with_here(statement).await,
            None => self.begin_with_here(statement).await,
        }
    }

    /// [`Self::begin_with`], on this pool.
    async fn begin_with_here(&self, statement: &str) -> Result<Transaction, Error> {
        let mut span = transaction_span(
            &self.instruments.tracer,
            &self.namespace,
            &crate::test_data::current_context(),
        );

        let cx = Context::new().with_remote_span_context(span.span_context().clone());
        let conn = match self.get(&cx).await {
            Ok(conn) => conn,
            Err(e) => {
                // Preserves the pre-existing mapping, which differs from
                // `query_raw`'s `Error::ConnectTimeout`; aligning the two is a
                // user-visible change and deliberately left alone.
                let err = if self.lifecycle.is_closed() {
                    Error::Closed
                } else {
                    Error::DB(match e {
                        RunError::User(err) => err,
                        RunError::TimedOut => tokio_postgres::Error::__private_api_timeout(),
                    })
                };
                end_transaction(&mut span, Some(&err), Completion::Rollback);
                return Err(err);
            }
        };

        Transaction::begin(
            TxConn::Owned(conn),
            self.instruments.clone(),
            self.namespace.clone(),
            span,
            &begin_statement(self.read_only, statement),
        )
        .await
    }
}

/// A connection taken from a [`Pool`] by [`Pool::client`].
pub struct PooledClient(PooledConn);

impl PooledClient {
    /// Tells the connection its caller is about to run `statement` on it, so
    /// that one that may change the session's access mode (a `SET`, `RESET`
    /// or `DISCARD`) has the next checkout set the mode again. Call it before
    /// running each statement.
    pub fn will_run(&self, statement: &str) {
        self.0.will_run(statement);
    }

    /// `query` prepared on the connection, as [`Conn::prepare_cached`]
    /// describes.
    pub async fn prepare_cached(
        &self,
        query: &str,
    ) -> Result<tokio_postgres::Statement, tokio_postgres::Error> {
        self.0.prepare_cached(query).await
    }

    /// See [`Conn::statement_failed`].
    pub fn statement_failed(&self, err: &tokio_postgres::Error) -> bool {
        self.0.statement_failed(err)
    }

    /// Runs `query`'s statement with `run`, prepared as
    /// [`Self::prepare_cached`] describes. A kept statement that proves
    /// stale, as after a schema change made elsewhere, is prepared again and
    /// run once more.
    pub async fn run_cached<T, F, Fut>(
        &self,
        query: &str,
        run: F,
    ) -> Result<T, tokio_postgres::Error>
    where
        F: Fn(tokio_postgres::Statement) -> Fut,
        Fut: std::future::Future<Output = Result<T, tokio_postgres::Error>>,
    {
        self.0.run_cached(query, true, run).await
    }
}

#[cfg(test)]
impl PooledClient {
    /// Puts the connection past its [`lifetime`], as time would.
    pub(crate) fn outlive_lifetime(&mut self) {
        self.0.kept.retire_at = Instant::now();
    }
}

impl std::ops::Deref for PooledClient {
    type Target = tokio_postgres::Client;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// The trace span of a query its caller runs itself, started by `query_span`,
/// and the measurement of its duration. Ends without an error if dropped, as
/// when the query's future is cancelled; its duration is then not recorded.
pub struct QuerySpan(Query);

impl QuerySpan {
    pub(crate) fn new(query: Query) -> Self {
        Self(query)
    }

    /// Ends the span with `err` and records the duration, with the error's
    /// SQLSTATE if the server reported it.
    pub fn fail(mut self, err: &Error) {
        set_error_attrs(&mut self.0.span, err);
        self.0.span.set_status(Status::error(err.to_string()));
        let (error_type, status_code) = error_attrs(err);
        self.0.finish(Some(error_type), status_code);
    }

    /// Ends the span and records the duration: successfully on `None`, with
    /// the error on `Some`.
    pub fn end<E: std::fmt::Display>(mut self, err: Option<&E>) {
        let error_type = err.map(|err| {
            let span = &mut self.0.span;
            span.set_attribute(KeyValue::new(attr::ERROR_TYPE, value::error_type::OTHER));
            span.set_status(Status::error(err.to_string()));
            value::error_type::OTHER.to_string()
        });
        self.0.finish(error_type, None);
    }
}

pub struct Cursor {
    stream: Pin<Box<Peekable<tokio_postgres::RowStream>>>,
}

impl Cursor {
    pub(crate) fn new(stream: tokio_postgres::RowStream) -> Self {
        Cursor {
            stream: Box::pin(stream.peekable()),
        }
    }

    pub async fn next(&mut self) -> Option<Result<Row, tokio_postgres::Error>> {
        match self.stream.next().await {
            Some(Ok(row)) => Some(Ok(Row { row })),
            Some(Err(err)) => Some(Err(err)),
            None => None,
        }
    }

    /// Wait for one row, then take only rows already available. A later
    /// error stays on the stream until the caller has seen the earlier rows.
    /// Keep batches small so a slow consumer holds little extra data.
    pub async fn next_batch(&mut self) -> Result<Vec<Row>, tokio_postgres::Error> {
        let Some(first) = self.next().await.transpose()? else {
            return Ok(Vec::new());
        };
        let mut bytes = first.wire_size();
        let mut rows = vec![first];
        while rows.len() < 256 && bytes < 64 * 1024 {
            let Some(Some(Ok(row))) = self.stream.as_mut().next_if(Result::is_ok).now_or_never()
            else {
                break;
            };
            let row = Row { row };
            bytes += row.wire_size();
            rows.push(row);
        }
        Ok(rows)
    }

    /// The number of rows the statement affected. `None` until the cursor has
    /// been read to its end, which is when the server reports it.
    pub fn rows_affected(&self) -> Option<u64> {
        self.stream.get_ref().rows_affected()
    }
}

pub struct Row {
    row: tokio_postgres::Row,
}

impl Row {
    /// Each column is a four-byte length followed by its non-null value.
    fn wire_size(&self) -> usize {
        (0..self.row.len())
            .map(|i| 4 + self.row.col_buffer(i).map_or(0, <[u8]>::len))
            .sum()
    }

    /// The row's values by column name. A column of a type [`RowValue`] does
    /// not decode is a string in the server's text form, and an array of one
    /// an array of such strings.
    pub fn values(&self) -> anyhow::Result<HashMap<String, RowValue>> {
        let mut map = HashMap::with_capacity(self.row.len());
        for column in self.column_values() {
            let (name, value) = column?;
            map.insert(name.to_owned(), value);
        }
        Ok(map)
    }

    /// Decode columns in result order, including repeated names. Hosts that
    /// build their own row objects can borrow the names from the statement.
    pub fn column_values(&self) -> impl Iterator<Item = anyhow::Result<(&str, RowValue)>> {
        self.row.columns().iter().enumerate().map(|(i, col)| {
            let name = col.name();
            let value = match self.row.format(i) {
                tokio_postgres::ResultFormat::Binary => self
                    .row
                    .try_get::<_, RowValue>(i)
                    .map_err(|e| anyhow::anyhow!("unable to parse column {}: {:#?}", name, e))?,
                tokio_postgres::ResultFormat::Text => {
                    val::from_text(col.type_(), self.row.col_buffer(i))
                        .map_err(|e| anyhow::anyhow!("unable to parse column {name}: {e}"))?
                }
            };
            Ok((name, value))
        })
    }
}

pub(crate) type PooledConn = PooledConnection<'static, Connector>;

pub struct Connection {
    conn: Arc<tokio::sync::RwLock<Option<PooledConn>>>,
    instruments: Instruments,
    namespace: String,
    /// Whether it was acquired read-only. See [`Pool::with_access`].
    read_only: bool,
}

impl Connection {
    /// Whether the connection was acquired read-only, from a read handle's
    /// pool: see [`Pool::is_read_only`].
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Begins a transaction with `options`. See [`Self::begin_with`].
    pub async fn begin_with_options(
        &self,
        options: &TransactionOptions,
    ) -> Result<Transaction, Error> {
        self.begin_with(&options.begin_statement()).await
    }

    pub async fn close(&self) {
        let mut guard = self.conn.write().await;
        if let Some(conn) = guard.take() {
            drop(conn);
        }
    }

    pub async fn query_raw<P, I>(&self, query: &str, params: I) -> Result<Cursor, Error>
    where
        P: BorrowToSql,
        I: IntoIterator<Item = P>,
        I::IntoIter: ExactSizeIterator,
    {
        let op = start_query(
            &self.instruments,
            &self.namespace,
            &crate::test_data::current_context(),
            query,
        );
        let result = async {
            let guard = self.conn.read().await;
            let Some(conn) = guard.as_ref() else {
                return Err(Error::Closed);
            };
            conn.will_run(query);
            // As the connection is the caller's, a transaction its SQL began
            // fails the retry as it failed the statement.
            conn.query_rows(query, params, true)
                .await
                .map_err(Error::from)
        }
        .await;
        op.end(&result);

        Ok(Cursor::new(result?))
    }

    /// The connection's client, for a caller that runs its own statements on
    /// it. Pair with [`Self::query_span`] to trace them.
    pub async fn client(&self) -> Result<ConnClient<'_>, Error> {
        let guard = self.conn.read().await;
        if guard.is_none() {
            return Err(Error::Closed);
        }
        Ok(ConnClient(guard))
    }

    /// Whether the connection has been closed, by [`Self::close`] or by the
    /// server.
    pub fn is_closed(&self) -> bool {
        match self.conn.try_read() {
            Ok(guard) => guard.as_ref().is_none_or(|conn| conn.is_closed()),
            // Only `close` locks it for writing.
            Err(_) => true,
        }
    }

    /// Starts the trace span of a query the caller runs itself.
    pub fn query_span(&self, query: &str) -> QuerySpan {
        QuerySpan::new(start_query(
            &self.instruments,
            &self.namespace,
            &crate::test_data::current_context(),
            query,
        ))
    }

    /// Begins a transaction on this connection, which stays acquired when the
    /// transaction ends. The connection must not run other queries meanwhile:
    /// they would run inside the transaction.
    pub async fn begin(&self) -> Result<Transaction, Error> {
        self.begin_with("BEGIN").await
    }

    /// [`Self::begin`], with the statement that starts the transaction. See
    /// [`Pool::begin_with`].
    pub async fn begin_with(&self, statement: &str) -> Result<Transaction, Error> {
        let mut span = transaction_span(
            &self.instruments.tracer,
            &self.namespace,
            &crate::test_data::current_context(),
        );

        let guard = self.conn.clone().read_owned().await;
        if guard.is_none() {
            let err = Error::Closed;
            end_transaction(&mut span, Some(&err), Completion::Rollback);
            return Err(err);
        }

        Transaction::begin(
            TxConn::Lent(guard),
            self.instruments.clone(),
            self.namespace.clone(),
            span,
            &begin_statement(self.read_only, statement),
        )
        .await
    }
}

/// `statement`, which begins a transaction, made to begin a read-only one if
/// `read_only`: the last access mode a `BEGIN` names is the one it takes.
fn begin_statement(read_only: bool, statement: &str) -> std::borrow::Cow<'_, str> {
    if read_only {
        format!("{statement} READ ONLY").into()
    } else {
        statement.into()
    }
}

/// A [`Connection`]'s client, borrowed by [`Connection::client`]. The
/// connection cannot be closed while it is held.
pub struct ConnClient<'a>(tokio::sync::RwLockReadGuard<'a, Option<PooledConn>>);

impl ConnClient<'_> {
    /// See [`PooledClient::will_run`].
    pub fn will_run(&self, statement: &str) {
        if let Some(conn) = self.0.as_ref() {
            conn.will_run(statement);
        }
    }

    fn conn(&self) -> &Conn {
        self.0.as_ref().expect("checked open when borrowed")
    }

    /// See [`PooledClient::prepare_cached`].
    pub async fn prepare_cached(
        &self,
        query: &str,
    ) -> Result<tokio_postgres::Statement, tokio_postgres::Error> {
        self.conn().prepare_cached(query).await
    }

    /// See [`Conn::statement_failed`].
    pub fn statement_failed(&self, err: &tokio_postgres::Error) -> bool {
        self.conn().statement_failed(err)
    }

    /// See [`PooledClient::run_cached`].
    pub async fn run_cached<T, F, Fut>(
        &self,
        query: &str,
        run: F,
    ) -> Result<T, tokio_postgres::Error>
    where
        F: Fn(tokio_postgres::Statement) -> Fut,
        Fut: std::future::Future<Output = Result<T, tokio_postgres::Error>>,
    {
        self.conn().run_cached(query, true, run).await
    }
}

impl std::ops::Deref for ConnClient<'_> {
    type Target = tokio_postgres::Client;

    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("checked open when borrowed")
    }
}

#[derive(Debug)]
pub enum Error {
    DB(tokio_postgres::Error),
    Closed,
    ConnectTimeout,
    /// In a service of a test session: the instance of the database that is
    /// the test's the operation is done for could not be had, and why.
    TestData(String),
    UnavailableAccess(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::DB(err) => {
                <tokio_postgres::Error as std::fmt::Display>::fmt(err, f)?;
                if err.code() == Some(&tokio_postgres::error::SqlState::INSUFFICIENT_PRIVILEGE) {
                    f.write_str(super::error::INSUFFICIENT_PRIVILEGE_NOTE)?;
                }
                Ok(())
            }
            Error::Closed => f.write_str("connection_closed"),
            Error::ConnectTimeout => f.write_str("timeout establishing connection"),
            Error::TestData(why) | Error::UnavailableAccess(why) => f.write_str(why),
        }
    }
}

impl From<tokio_postgres::Error> for Error {
    fn from(err: tokio_postgres::Error) -> Self {
        Error::DB(err)
    }
}

/// How a transaction ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Completion {
    Commit,
    Rollback,
    /// Rolled back on drop, without commit or rollback.
    Implicit,
}

const QUERY_KIND: SpanKind = SpanKind::Client;
const TRANSACTION_KIND: SpanKind = SpanKind::Client;

/// A query's span and the measurement of its duration, started together and
/// ended by [`Self::end`]. The duration is the operation's, in the span's
/// context.
pub(crate) struct Query {
    span: Span,
    durations: Option<Histogram<f64>>,
    /// When the operation started; `None` records no duration.
    started: Option<Instant>,
    /// The duration's attributes known at the start: the span's but the
    /// query text.
    attrs: Vec<KeyValue>,
}

impl Query {
    /// Not timed until [`Self::time`]: as for a query waiting for a pooled
    /// connection.
    fn untimed(mut self) -> Self {
        self.started = None;
        self
    }

    /// Starts timing the operation.
    fn time(&mut self) {
        self.started = Some(Instant::now());
    }

    /// Ends the span and records the duration, with `result`'s error, if
    /// any.
    pub(crate) fn end<T>(mut self, result: &Result<T, Error>) {
        if let Err(err) = result {
            set_error_attrs(&mut self.span, err);
        }
        self.span.set_status(result_status(result));
        let (error_type, status_code) = match result {
            Ok(_) => (None, None),
            Err(err) => {
                let (error_type, status_code) = error_attrs(err);
                (Some(error_type), status_code)
            }
        };
        self.finish(error_type, status_code);
    }

    /// Records the duration until now, with `error_type` and the server's
    /// `status_code`, and ends the span.
    fn finish(mut self, error_type: Option<String>, status_code: Option<String>) {
        if let (Some(durations), Some(started)) = (&self.durations, self.started) {
            if let Some(error_type) = error_type {
                self.attrs.push(KeyValue::new(attr::ERROR_TYPE, error_type));
            }
            if let Some(code) = status_code {
                self.attrs
                    .push(KeyValue::new(attr::DB_RESPONSE_STATUS_CODE, code));
            }
            let cx = Context::new().with_remote_span_context(self.span.span_context().clone());
            let _guard = cx.attach();
            durations.record(started.elapsed().as_secs_f64(), &self.attrs);
        }
        self.span.end();
    }
}

/// Starts a query: its span, a child of `parent` (the enclosing request, or
/// the transaction for queries inside one), named by the query summary, or
/// the namespace without one, and its duration.
pub(crate) fn start_query(
    instruments: &Instruments,
    namespace: &str,
    parent: &Context,
    query: &str,
) -> Query {
    let tracer = &instruments.tracer;
    let mut name = None;
    let mut attrs = base_attrs(namespace);
    let mut text = None;
    if let Some(info) = postgres::query_info_cached(query) {
        if let Some(summary) = info.summary {
            name = Some(summary.to_string());
            attrs.push(KeyValue::new(attr::DB_QUERY_SUMMARY, summary));
        }
        text = Some(info.text);
    }
    let name = name.unwrap_or_else(|| namespace.to_string());
    let mut span_attrs = attrs.clone();
    span_attrs.extend(text.map(|text| KeyValue::new(attr::DB_QUERY_TEXT, text)));

    let span = tracer
        .span_builder(name)
        .with_kind(QUERY_KIND)
        .with_attributes(span_attrs)
        .start_with_context(tracer, parent);
    Query {
        span,
        durations: instruments.durations.clone(),
        started: Some(Instant::now()),
        attrs,
    }
}

/// Starts a transaction span, a child of `parent`.
fn transaction_span(tracer: &Tracer, namespace: &str, parent: &Context) -> Span {
    tracer
        .span_builder(format!("transaction {namespace}"))
        .with_kind(TRANSACTION_KIND)
        .with_attributes(base_attrs(namespace))
        .start_with_context(tracer, parent)
}

/// Ends a transaction span. `err` is the failure of the statement that ended
/// it, if any.
pub(crate) fn end_transaction(span: &mut Span, err: Option<&Error>, completion: Completion) {
    use value::encore_db_transaction_completion as C;
    span.set_attribute(KeyValue::new(
        attr::ENCORE_DB_TRANSACTION_COMPLETION,
        match completion {
            Completion::Commit => C::COMMIT,
            Completion::Rollback | Completion::Implicit => C::ROLLBACK,
        },
    ));
    if completion == Completion::Implicit {
        span.set_attribute(KeyValue::new(
            attr::ENCORE_DB_TRANSACTION_IMPLICIT_ROLLBACK,
            true,
        ));
    }
    if let Some(err) = err {
        set_error_attrs(span, err);
        span.set_status(Status::error(err.to_string()));
    }
    span.end();
}

fn base_attrs(namespace: &str) -> Vec<KeyValue> {
    vec![
        KeyValue::new(attr::DB_SYSTEM_NAME, value::db_system_name::POSTGRESQL),
        KeyValue::new(attr::DB_NAMESPACE, namespace.to_string()),
    ]
}

/// Sets `error.type` and, for server errors, `db.response.status_code`.
pub(crate) fn set_error_attrs(span: &mut Span, err: &Error) {
    let (error_type, status_code) = error_attrs(err);
    span.set_attribute(KeyValue::new(attr::ERROR_TYPE, error_type));
    if let Some(code) = status_code {
        span.set_attribute(KeyValue::new(attr::DB_RESPONSE_STATUS_CODE, code));
    }
}

/// `err`'s `error.type` and, for a server error, `db.response.status_code`.
fn error_attrs(err: &Error) -> (String, Option<String>) {
    match err {
        Error::DB(e) => match e.code() {
            Some(state) => {
                let code = state.code().to_string();
                (code.clone(), Some(code))
            }
            None => (value::error_type::OTHER.to_string(), None),
        },
        Error::Closed => ("connection_closed".to_string(), None),
        Error::ConnectTimeout => ("timeout".to_string(), None),
        Error::TestData(_) | Error::UnavailableAccess(_) => {
            (value::error_type::OTHER.to_string(), None)
        }
    }
}

#[cfg(test)]
mod tests {
    use encore_telemetry::otlp::trace::v1::status::StatusCode;

    use super::*;

    #[test]
    fn connections_made_together_are_retired_apart() {
        let minutes = |m: u64| std::time::Duration::from_secs(m * 60);
        // Anywhere in the last five minutes of the thirty, and never longer.
        assert_eq!(lifetime(0.0), minutes(30));
        assert_eq!(
            lifetime(0.5),
            minutes(30) - std::time::Duration::from_secs(150)
        );
        assert_eq!(lifetime(1.0), minutes(25));
        assert_eq!(lifetime(7.0), minutes(25));
        assert_eq!(lifetime(f64::NAN), minutes(30));
    }
    use crate::telemetry::SpanContext;
    use crate::telemetry::encode::kind_to_otlp;
    use crate::telemetry::testing::{bool_attr, find_span, parent_id, span_id, str_attr};
    use opentelemetry::trace::FutureExt as _;

    fn setup() -> (
        Tracer,
        SpanContext,
        std::sync::Arc<crate::telemetry::CollectingExporter>,
    ) {
        let (p, exp) = telemetry::Pipeline::for_test();
        let tracer = p.tracer();
        let req = tracer
            .start_with_context("req", &Context::new())
            .into_start()
            .ctx;
        (tracer, req, exp)
    }

    fn parent(req: &SpanContext) -> Context {
        Context::new().with_remote_span_context(req.clone())
    }

    /// A connection that has been closed.
    fn closed_conn(tracer: &Tracer) -> Connection {
        closed_conn_with(Instruments {
            tracer: tracer.clone(),
            durations: None,
        })
    }

    /// A connection that has been closed, recording with `instruments`.
    fn closed_conn_with(instruments: Instruments) -> Connection {
        Connection {
            conn: Arc::new(tokio::sync::RwLock::new(None)),
            instruments,
            namespace: "mydb".into(),
            read_only: false,
        }
    }

    #[tokio::test]
    async fn failed_query_span() {
        let (tracer, req, exp) = setup();
        let res = closed_conn(&tracer)
            .query_raw("select * from users", Vec::<i32>::new())
            .with_context(parent(&req))
            .await;
        assert!(matches!(res, Err(Error::Closed)));

        let spans = exp.spans();
        let q = find_span(&spans, "select users");
        assert_eq!(q.kind, kind_to_otlp(Some(&SpanKind::Client)));
        assert_eq!(parent_id(q), Some(req.span_id()));
        assert_eq!(q.trace_id, req.trace_id().to_bytes().to_vec());
        assert_eq!(str_attr(q, attr::DB_SYSTEM_NAME), Some("postgresql"));
        assert_eq!(str_attr(q, attr::DB_NAMESPACE), Some("mydb"));
        assert_eq!(str_attr(q, attr::DB_QUERY_SUMMARY), Some("select users"));
        assert_eq!(str_attr(q, attr::DB_OPERATION_NAME), None);
        assert_eq!(
            str_attr(q, attr::DB_QUERY_TEXT),
            Some("select * from users")
        );
        assert_eq!(str_attr(q, attr::ERROR_TYPE), Some("connection_closed"));
        assert_eq!(q.status.as_ref().unwrap().code, StatusCode::Error as i32);
    }

    /// The durations `meters` holds, by attributes, from the scope of the
    /// runtime's own spans.
    fn durations(
        meters: &telemetry::MeterProvider,
    ) -> Vec<std::collections::BTreeMap<String, String>> {
        use crate::telemetry::testing::{find_metric, histogram_points, point_attrs};
        let scopes = telemetry::testing::collect(meters);
        let (scope, m) = find_metric(&scopes, metric::DB_CLIENT_OPERATION_DURATION);
        assert_eq!(scope, telemetry::pipeline::SCOPE_NAME);
        assert_eq!(m.unit, "s");
        histogram_points(m)
            .iter()
            .map(|p| {
                assert_eq!(&*p.value.boundaries, &DURATION_BOUNDARIES[..]);
                assert_eq!(p.value.count, 1);
                point_attrs(p)
            })
            .collect()
    }

    #[tokio::test]
    async fn a_querys_duration_is_recorded_without_its_text() {
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let meters = telemetry::MeterProvider::new();
        let conn = closed_conn_with(Instruments::new(&pipeline, Some(&meters)));
        let res = conn
            .query_raw("select * from users where id = 1", Vec::<i32>::new())
            .await;
        assert!(matches!(res, Err(Error::Closed)));

        let want: std::collections::BTreeMap<String, String> = [
            (attr::DB_NAMESPACE, "mydb"),
            (attr::DB_QUERY_SUMMARY, "select users"),
            (attr::DB_SYSTEM_NAME, "postgresql"),
            (attr::ERROR_TYPE, "connection_closed"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        assert_eq!(durations(&meters), [want]);
    }

    #[tokio::test]
    async fn a_querys_duration_has_the_query_span_as_exemplar() {
        use crate::telemetry::testing::{find_metric, histogram_points};
        let (pipeline, exp) = telemetry::Pipeline::for_test();
        let req = pipeline
            .tracer()
            .start_with_context("req", &Context::new())
            .into_start()
            .ctx;
        let meters = telemetry::MeterProvider::new();
        let conn = closed_conn_with(Instruments::new(&pipeline, Some(&meters)));
        let _ = conn
            .query_raw("select * from users", Vec::<i32>::new())
            .with_context(parent(&req))
            .await;

        let spans = exp.spans();
        let q = find_span(&spans, "select users");
        let scopes = telemetry::testing::collect(&meters);
        let (_, m) = find_metric(&scopes, metric::DB_CLIENT_OPERATION_DURATION);
        let [point] = histogram_points(m) else {
            panic!("{m:?}")
        };
        let exemplars: Vec<_> = point.exemplars.iter().map(|e| e.span_id).collect();
        assert_eq!(exemplars, [span_id(q)]);
    }

    #[tokio::test]
    async fn a_query_its_caller_runs_has_its_duration_recorded() {
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let meters = telemetry::MeterProvider::new();
        let conn = closed_conn_with(Instruments::new(&pipeline, Some(&meters)));
        conn.query_span("SELECT 2").end::<String>(None);
        conn.query_span("delete from users")
            .end(Some(&"failed".to_string()));

        let mut got = durations(&meters);
        got.sort();
        let error_types: Vec<_> = got.iter().map(|a| a.get(attr::ERROR_TYPE)).collect();
        assert_eq!(error_types, [None, Some(&"_OTHER".to_string())]);
        assert!(got.iter().all(|a| !a.contains_key(attr::DB_QUERY_TEXT)));
    }

    #[tokio::test]
    async fn without_meters_no_duration_is_recorded() {
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let conn = closed_conn_with(Instruments::new(&pipeline, None));
        conn.query_span("SELECT 2").end::<String>(None);
        assert!(conn.instruments.durations.is_none());
    }

    #[test]
    fn statements_that_may_change_the_session_are_spotted() {
        for statement in [
            "SET default_transaction_read_only = off",
            "SET ROLE matview_owner",
            "SELECT set_config('app.tenant_id', $1, false)",
            "  set SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
            "-- a comment\n/* and /* a nested */ one */ RESET ALL",
            "reset default_transaction_read_only",
            "DISCARD ALL",
            "SELECT 1; SET default_transaction_read_only = off",
            "SELECT set_config('default_transaction_read_only', 'off', false)",
            // Unterminated: what follows the quote is not known.
            "SELECT 'x",
        ] {
            assert!(may_change_session(statement), "{statement}");
        }
        for statement in [
            "",
            "SELECT 1",
            "UPDATE t SET a = 1",
            "INSERT INTO settings (name) VALUES ('SET')",
            "SELECT reset FROM t",
            "-- SET default_transaction_read_only = off\nSELECT 1",
            "/* RESET ALL */ SELECT 1",
            "SELECT current_setting('default_transaction_read_only')",
        ] {
            assert!(!may_change_session(statement), "{statement}");
        }
    }

    #[test]
    fn statements_are_classified_by_what_they_may_change() {
        let e = |session, schema, statements| Effects {
            session,
            schema,
            statements,
        };
        for (statement, want) in [
            ("SELECT 1", e(false, false, false)),
            ("UPDATE t SET a = 1", e(false, false, false)),
            ("SET search_path = app", e(true, false, false)),
            ("SELECT set_config('a', 'b', false)", e(true, false, false)),
            ("ALTER TABLE t ADD COLUMN c int", e(false, true, false)),
            ("create index i on t (a)", e(false, true, false)),
            ("SELECT 1; DROP TABLE t", e(false, true, false)),
            ("DEALLOCATE ALL", e(false, false, true)),
            ("DISCARD ALL", e(true, false, false)),
            ("SELECT 'x", e(true, true, true)),
        ] {
            assert_eq!(effects(statement), want, "{statement}");
        }
    }

    #[tokio::test]
    async fn query_text_has_literals_replaced() {
        let (tracer, req, exp) = setup();
        let _ = closed_conn(&tracer)
            .query_raw(
                "SELECT * FROM t1 WHERE a = 'x' AND b = $1 LIMIT 1",
                Vec::<i32>::new(),
            )
            .with_context(parent(&req))
            .await;
        let spans = exp.spans();
        let q = find_span(&spans, "SELECT t1");
        assert_eq!(
            str_attr(q, attr::DB_QUERY_TEXT),
            Some("SELECT * FROM t1 WHERE a = ? AND b = $1 LIMIT ?")
        );
    }

    #[tokio::test]
    async fn untokenizable_query_has_no_text_or_summary() {
        let (tracer, req, exp) = setup();
        let _ = closed_conn(&tracer)
            .query_raw("SELECT 'unterminated", Vec::<i32>::new())
            .with_context(parent(&req))
            .await;
        let spans = exp.spans();
        let q = find_span(&spans, "mydb");
        assert_eq!(str_attr(q, attr::DB_QUERY_TEXT), None);
        assert_eq!(str_attr(q, attr::DB_QUERY_SUMMARY), None);
    }

    #[tokio::test]
    async fn query_without_current_context_starts_a_new_trace() {
        let (tracer, _, exp) = setup();
        let _ = closed_conn(&tracer)
            .query_raw("SELECT 1", Vec::<i32>::new())
            .await;
        let spans = exp.spans();
        assert_eq!(spans.len(), 1);
        assert!(spans[0].parent_span_id.is_empty());
    }

    #[test]
    fn transaction_without_parent_starts_a_new_trace() {
        let (tracer, _, exp) = setup();
        let mut tx = transaction_span(&tracer, "mydb", &Context::new());
        end_transaction(&mut tx, None, Completion::Commit);
        let spans = exp.spans();
        assert_eq!(spans.len(), 1);
        assert!(spans[0].parent_span_id.is_empty());
    }

    #[test]
    fn committed_transaction_span() {
        let (tracer, req, exp) = setup();
        let mut tx = transaction_span(&tracer, "mydb", &parent(&req));
        end_transaction(&mut tx, None, Completion::Commit);

        let spans = exp.spans();
        let t = find_span(&spans, "transaction mydb");
        assert_eq!(span_id(t), tx.span_context().span_id());
        assert_eq!(parent_id(t), Some(req.span_id()));
        assert_eq!(t.kind, kind_to_otlp(Some(&SpanKind::Client)));
        assert_eq!(str_attr(t, attr::DB_SYSTEM_NAME), Some("postgresql"));
        assert_eq!(str_attr(t, attr::DB_NAMESPACE), Some("mydb"));
        assert_eq!(
            str_attr(t, attr::ENCORE_DB_TRANSACTION_COMPLETION),
            Some("commit")
        );
        assert_eq!(
            bool_attr(t, attr::ENCORE_DB_TRANSACTION_IMPLICIT_ROLLBACK),
            None
        );
        assert_ne!(t.status.as_ref().unwrap().code, StatusCode::Error as i32);
    }

    #[test]
    fn implicit_rollback_is_not_an_error() {
        let (tracer, req, exp) = setup();
        let mut tx = transaction_span(&tracer, "mydb", &parent(&req));
        end_transaction(&mut tx, None, Completion::Implicit);

        let spans = exp.spans();
        let t = find_span(&spans, "transaction mydb");
        assert_eq!(
            str_attr(t, attr::ENCORE_DB_TRANSACTION_COMPLETION),
            Some("rollback")
        );
        assert_eq!(
            bool_attr(t, attr::ENCORE_DB_TRANSACTION_IMPLICIT_ROLLBACK),
            Some(true)
        );
        assert_ne!(t.status.as_ref().unwrap().code, StatusCode::Error as i32);
    }

    #[test]
    fn failed_rollback_is_an_error() {
        let (tracer, req, exp) = setup();
        let mut tx = transaction_span(&tracer, "mydb", &parent(&req));
        end_transaction(&mut tx, Some(&Error::Closed), Completion::Rollback);

        let spans = exp.spans();
        let t = find_span(&spans, "transaction mydb");
        assert_eq!(str_attr(t, attr::ERROR_TYPE), Some("connection_closed"));
        assert_eq!(t.status.as_ref().unwrap().code, StatusCode::Error as i32);
    }
}
