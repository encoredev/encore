//! Postgres databases.
//!
//! Databases are declared at module scope. Connection pools are initialized
//! lazily on the first query and reused across calls.
//!
//! ```no_run
//! use encore::storage::postgres::{self, Database};
//!
//! static DB: Database = Database::new("hello").migrations("./migrations");
//!
//! async fn rename(id: i64, name: &str) -> Result<Option<String>, postgres::Error> {
//!     DB.execute("UPDATE users SET name = $2 WHERE id = $1", &[&id, &name])
//!         .await?;
//!     let row = DB
//!         .query_opt("SELECT email FROM users WHERE id = $1", &[&id])
//!         .await?;
//!     Ok(row.map(|row| row.get("email")))
//! }
//! ```
//!
//! # Queries
//!
//! Query methods mirror [`tokio_postgres::Client`] (`query`, `query_one`,
//! `query_opt`, `query_raw`, `execute`, `batch_execute`, and so on) and return
//! this module's [`Error`]. Supporting types ([`Row`], [`Statement`],
//! [`types::ToSql`], etc.) match their `tokio_postgres` counterparts.
//!
//! Calling query methods directly on [`Database`] uses read-write privileges.
//! Because calls appear directly on the `static`, Encore can analyze them
//! statically and grant each service only the permissions it uses.
//!
//! Unlike a single `tokio_postgres` client, [`Database`] manages a connection
//! pool. Operations that require a dedicated connection—such as prepared
//! statements or `COPY`—are available on [`Connection`] (via
//! [`Database::acquire`]) and [`Transaction`].
//!
//! # References
//!
//! Because Encore analyzes database usage statically, a [`Database`] cannot be
//! passed around by value. To pass a database to helper functions or libraries,
//! create a [`DatabaseRef`] with the privileges it needs—[`Database::read`],
//! [`Database::write`], or [`Database::admin`]—which grants that access level
//! to the service:
//!
//! ```no_run
//! use encore::storage::postgres::{Database, Error, Queryable};
//!
//! static DB: Database = Database::named("hello");
//!
//! // Library code asks for something to query, as a trait.
//! async fn count(db: &impl Queryable) -> Result<i64, Error> {
//!     let row = db.query_one("SELECT count(*) FROM users", &[]).await?;
//!     Ok(row.get(0))
//! }
//!
//! async fn users() -> Result<i64, Error> {
//!     count(&DB.read()).await
//! }
//! ```
//!
//! [`Queryable`] is also implemented by [`Transaction`] and [`Connection`], so
//! the same helper functions work inside transactions and on acquired
//! connections. [`Database`] itself does not implement [`Queryable`]:
//!
//! ```compile_fail,E0277
//! # use encore::storage::postgres::{Database, Error, Queryable};
//! # static DB: Database = Database::named("hello");
//! # async fn count(db: &impl Queryable) -> Result<i64, Error> {
//! #     let row = db.query_one("SELECT count(*) FROM users", &[]).await?;
//! #     Ok(row.get(0))
//! # }
//! async fn users() -> Result<i64, Error> {
//!     count(&DB).await
//! }
//! ```
//!
//! # Errors
//!
//! Failed queries return this module's [`Error`]:
//!
//! - [`Error::Database`]: a [`DatabaseError`] reported by Postgres (including
//!   its SQLSTATE, a typed [`ErrorCode`] for common cases, and optional
//!   [`ErrorDetails`] such as constraint or table name), or
//!   [`ErrorCode::ConnectionFailure`] if the database could not be reached.
//! - [`Error::NoRows`]: `query_one` returned no rows.
//! - [`Error::TooManyRows`]: `query_one` or `query_opt` returned more than one
//!   row.
//! - [`Error::Other`]: a client-side error, such as a parameter type mismatch
//!   or a value that could not be decoded.
//!
//! [`Error`] does not automatically convert into
//! [`encore::Error`](crate::Error). Match on it where the error kind matters:
//!
//! ```no_run
//! use encore::storage::postgres::{Database, DatabaseError, Error, ErrorCode};
//!
//! static DB: Database = Database::named("hello");
//!
//! async fn email(id: i64) -> Result<Option<String>, Error> {
//!     match DB.query_one("SELECT email FROM users WHERE id = $1", &[&id]).await {
//!         Ok(row) => Ok(Some(row.get("email"))),
//!         Err(Error::NoRows) => Ok(None),
//!         Err(err) => Err(err),
//!     }
//! }
//!
//! async fn add(email: &str) -> Result<bool, Error> {
//!     match DB.execute("INSERT INTO users (email) VALUES ($1)", &[&email]).await {
//!         Ok(_) => Ok(true),
//!         Err(Error::Database(DatabaseError {
//!             code: ErrorCode::UniqueViolation,
//!             ..
//!         })) => Ok(false),
//!         Err(err) => Err(err),
//!     }
//! }
//! ```
//!
//! Where a function returns [`encore::Error`](crate::Error), such as an API
//! endpoint or Pub/Sub handler, convert it with the appropriate error code:
//!
//! ```no_run
//! # use encore::storage::postgres::Database;
//! # static DB: Database = Database::named("hello");
//! async fn record(name: &str) -> Result<(), encore::Error> {
//!     DB.execute("INSERT INTO users (name) VALUES ($1)", &[&name])
//!         .await
//!         .map_err(|e| encore::Error::internal(e.to_string()))?;
//!     Ok(())
//! }
//! ```
//!
//! [`tokio_postgres::Client`]: https://docs.rs/tokio-postgres/latest/tokio_postgres/struct.Client.html

mod row;
#[cfg(test)]
mod tests;
pub mod types;

use std::future::Future;
use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use bytes::Buf;
use encore_sdk_core::postgres::Access as CoreAccess;
use encore_sdk_core::postgres::IsolationLevel as CoreIsolationLevel;
use encore_sdk_core::postgres::{self, Pool, QuerySpan, TransactionOptions};

use crate::runtime::core;
use crate::testing;

use self::row::{ConnId, StatementRef};
use self::types::{BorrowToSql, Param, ToSql, Type};

pub use self::row::{Column, Row, RowIndex, RowStream, Statement, ToStatement};
pub use encore_sdk_core::postgres::{DatabaseError, ErrorCode, ErrorDetails};
pub use tokio_postgres::{
    CopyInSink, CopyOutStream, IsolationLevel, SimpleColumn, SimpleQueryMessage, SimpleQueryRow,
};

/// A Postgres database, backed by a lazily-built connection pool.
pub struct Database {
    name: &'static str,
    /// Read by Encore's parser from the declaration, not by the runtime.
    #[allow(dead_code)]
    migrations: Option<&'static str>,
    pool: OnceLock<Arc<Pool>>,
}

impl Database {
    /// Declares a new Postgres database.
    ///
    /// This function is `const` so it can initialize a module-scope `static`.
    /// The connection pool is created on first use. Chain builder methods to
    /// configure options:
    ///
    /// ```no_run
    /// use encore::storage::postgres::Database;
    ///
    /// static DB: Database = Database::new("hello").migrations("./migrations");
    /// ```
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            migrations: None,
            pool: OnceLock::new(),
        }
    }

    /// References an existing Postgres database by name. To declare a new
    /// database, use [`Database::new`] instead.
    ///
    /// `name` must be a string literal so Encore can resolve it statically.
    /// Referenced databases take no configuration options; options are set
    /// where the database is declared.
    ///
    /// ```no_run
    /// use encore::storage::postgres::Database;
    ///
    /// static DB: Database = Database::named("hello");
    /// ```
    pub const fn named(name: &'static str) -> Self {
        Self::new(name)
    }

    /// Sets the directory containing the database's migration files.
    ///
    /// `path` must be a slash-separated subdirectory path relative to the file
    /// declaring the database (for example, `"./migrations"`).
    ///
    /// Must be called as part of the `static` declaration.
    pub const fn migrations(mut self, path: &'static str) -> Self {
        self.migrations = Some(path);
        self
    }

    /// Attaches a classification tag (`key`, `value`) to the database, such as
    /// `.tag("data", "pci")`, for policy evaluation.
    ///
    /// Call once per tag with unique keys. Both `key` and `value` must be
    /// string literals of at most 63 characters (up to 32 tags per database).
    /// Keys may contain lowercase letters, digits, `_`, and `-`, must start
    /// with a letter, and cannot start with `encore` (reserved for Encore).
    /// Values use the same character set or may be empty.
    ///
    /// Must be called as part of the `static` declaration.
    ///
    /// ```no_run
    /// use encore::storage::postgres::Database;
    ///
    /// static DB: Database = Database::new("payments")
    ///     .migrations("./migrations")
    ///     .tag("data", "pci");
    /// ```
    pub const fn tag(self, _key: &'static str, _value: &'static str) -> Self {
        self
    }

    /// A handle to the database with admin-level privileges.
    ///
    /// `const`, so a handle can initialize a module-scope `static`.
    pub const fn admin(&'static self) -> DatabaseRef {
        DatabaseRef {
            db: self,
            access: Access::Admin,
        }
    }

    /// A handle to the database with read-write privileges.
    pub const fn write(&'static self) -> DatabaseRef {
        DatabaseRef {
            db: self,
            access: Access::Write,
        }
    }

    /// A handle to the database with read-only privileges, which may connect
    /// to a read replica. To always read from the primary server, use
    /// [`Database::read_primary`].
    ///
    /// ```no_run
    /// use encore::storage::postgres::{Database, DatabaseRef};
    ///
    /// static DB: Database = Database::named("hello");
    /// static REPORTS: DatabaseRef = DB.read();
    /// ```
    pub const fn read(&'static self) -> DatabaseRef {
        DatabaseRef {
            db: self,
            access: Access::Read { primary: false },
        }
    }

    /// A handle to the database with read-only privileges that connects to the
    /// primary server, even if there are read replicas available.
    pub const fn read_primary(&'static self) -> DatabaseRef {
        DatabaseRef {
            db: self,
            access: Access::Read { primary: true },
        }
    }

    /// The pool queries run on: the database's own, or under `encore test` the
    /// one of the current test's instance of it (see [`crate::testing`]).
    fn pool(&self) -> Result<Arc<Pool>, Error> {
        if let Some(test) = testing::active().map_err(test_err)? {
            return test.database_pool(self.name).map_err(test_err);
        }
        if let Some(pool) = self.pool.get() {
            return Ok(pool.clone());
        }
        let pool = core()
            .postgres()
            .database(&self.name.into())
            .pool()
            .map_err(db_err)?;
        // A concurrent caller may win the race; either way `get` returns a pool.
        let _ = self.pool.set(Arc::new(pool));
        Ok(self.pool.get().expect("pool just set").clone())
    }

    /// Begin a transaction, on a connection of its own from the pool.
    ///
    /// The returned [`Transaction`] rolls back when dropped, so an early return
    /// cannot leave one open. Commit explicitly:
    ///
    /// ```ignore
    /// let tx = DB.transaction().await?;
    /// tx.execute("INSERT INTO items (name) VALUES ($1)", &[&name]).await?;
    /// tx.commit().await?;
    /// ```
    pub async fn transaction(&self) -> Result<Transaction<'static>, Error> {
        self.begin(CoreAccess::ReadWrite, &TransactionOptions::default())
            .await
    }

    /// A builder for a transaction with its characteristics set: isolation
    /// level, read-only, deferrable.
    ///
    /// ```ignore
    /// let tx = DB.build_transaction()
    ///     .isolation_level(IsolationLevel::Serializable)
    ///     .read_only(true)
    ///     .start()
    ///     .await?;
    /// ```
    pub fn build_transaction(&self) -> TransactionBuilder<'_> {
        TransactionBuilder::new(Target::Database(self, CoreAccess::ReadWrite))
    }

    /// The pool a handle with `access` runs on. See [`Pool::with_access`].
    fn pool_for(&self, access: CoreAccess) -> Result<Pool, Error> {
        self.pool()?.with_access(access).map_err(db_err)
    }

    async fn begin(
        &self,
        access: CoreAccess,
        options: &TransactionOptions,
    ) -> Result<Transaction<'static>, Error> {
        let pool = self.pool_for(access)?;
        check_options(options, pool.is_read_only())?;
        let inner = pool.begin_with_options(options).await.map_err(db_err)?;
        Ok(Transaction::new(inner, ConnId::new()))
    }

    /// Acquire a connection from the database's connection pool. It is returned
    /// to the pool when closed or dropped.
    pub async fn acquire(&self) -> Result<Connection, Error> {
        self.acquire_as(CoreAccess::ReadWrite).await
    }

    async fn acquire_as(&self, access: CoreAccess) -> Result<Connection, Error> {
        let inner = self.pool_for(access)?.acquire().await.map_err(db_err)?;
        Ok(Connection {
            inner,
            id: ConnId::new(),
        })
    }

    /// Returns a read-write Postgres connection string for use with external
    /// clients.
    ///
    /// Connections go through the runtime's local proxy to the database. For a
    /// read-only connection string, call [`DatabaseRef::connection_string`] on
    /// a read handle.
    pub fn connection_string(&self) -> Result<String, Error> {
        self.connection_string_as(CoreAccess::ReadWrite)
    }

    fn connection_string_as(&self, access: CoreAccess) -> Result<String, Error> {
        if let Some(test) = testing::active().map_err(test_err)? {
            return test
                .database_connection_string(self.name, access)
                .map_err(test_err);
        }
        Ok(core()
            .postgres()
            .database(&self.name.into())
            .proxy_conn_string(access))
    }
}

/// The privileges a [`DatabaseRef`] was made with.
///
/// What the service is granted comes from the calls that make the handles,
/// which Encore's parser reads. Which connections a handle's statements run on
/// the runtime decides from it: a read handle's are read-only, so a write
/// fails with `read_only_sql_transaction` (SQLSTATE 25006) and a transaction
/// is read-only. See [`Pool::with_access`].
#[derive(Clone, Copy)]
enum Access {
    Admin,
    Write,
    Read { primary: bool },
}

impl Access {
    /// The access the runtime runs the handle's statements with.
    fn core(self) -> CoreAccess {
        match self {
            Access::Admin => CoreAccess::Admin,
            Access::Write => CoreAccess::ReadWrite,
            Access::Read { primary: false } => CoreAccess::Read,
            Access::Read { primary: true } => CoreAccess::ReadPrimary,
        }
    }
}

/// A handle to a [`Database`] with a fixed privilege level, created by
/// [`Database::admin`], [`Database::write`], [`Database::read`], or
/// [`Database::read_primary`].
///
/// `DatabaseRef` is `Copy` and can be freely passed to other code. On a read
/// handle, statements run on read-only connections: writes fail with
/// `read_only_sql_transaction` (SQLSTATE 25006) and transactions default to
/// read-only. If no separate read-only pool is configured, the read handle
/// shares the primary pool with `default_transaction_read_only` enabled; this
/// prevents accidental writes, though SQL running `SET
/// default_transaction_read_only = off` on the same connection can bypass it.
/// Against untrusted code, writes are enforced by the read-only database role.
///
/// `DatabaseRef` also implements [`Queryable`], which helper functions can take
/// instead so they also work inside a [`Transaction`] or on a [`Connection`].
#[derive(Clone, Copy)]
pub struct DatabaseRef {
    db: &'static Database,
    access: Access,
}

impl DatabaseRef {
    /// See [`Database::transaction`]. On a read handle the transaction is
    /// read-only.
    pub async fn transaction(&self) -> Result<Transaction<'static>, Error> {
        self.db
            .begin(self.access.core(), &TransactionOptions::default())
            .await
    }

    /// See [`Database::build_transaction`]. On a read handle the transaction
    /// is read-only: [`TransactionBuilder::start`] refuses
    /// `read_only(false)`.
    pub fn build_transaction(&self) -> TransactionBuilder<'static> {
        TransactionBuilder::new(Target::Database(self.db, self.access.core()))
    }

    /// See [`Database::acquire`]. On a read handle the connection is
    /// read-only, as are the transactions begun on it.
    pub async fn acquire(&self) -> Result<Connection, Error> {
        self.db.acquire_as(self.access.core()).await
    }

    /// Returns a Postgres connection string for use with external clients. See
    /// [`Database::connection_string`].
    ///
    /// On a read handle, connections use the read-only pool and role when
    /// available, or the primary pool otherwise. In either case the session
    /// starts with `default_transaction_read_only` enabled, so writes fail with
    /// `read_only_sql_transaction` (SQLSTATE 25006) unless overridden in SQL
    /// (and the read-only pool's database role rejects writes regardless).
    pub fn connection_string(&self) -> Result<String, Error> {
        self.db.connection_string_as(self.access.core())
    }
}

/// A dedicated connection acquired from a database pool via
/// [`Database::acquire`], returned to the pool when closed or dropped.
///
/// In addition to the standard query methods, `Connection` supports operations
/// that require a dedicated connection, such as prepared statements and `COPY`.
pub struct Connection {
    inner: postgres::Connection,
    id: ConnId,
}

impl Connection {
    /// Begin a transaction on the connection. The connection is borrowed until
    /// the transaction ends, and stays acquired afterwards.
    pub async fn transaction(&mut self) -> Result<Transaction<'_>, Error> {
        self.begin(&TransactionOptions::default()).await
    }

    /// A builder for a transaction with its characteristics set. See
    /// [`Database::build_transaction`].
    pub fn build_transaction(&mut self) -> TransactionBuilder<'_> {
        TransactionBuilder::new(Target::Connection(self))
    }

    async fn begin(&mut self, options: &TransactionOptions) -> Result<Transaction<'_>, Error> {
        check_options(options, self.inner.is_read_only())?;
        let inner = self
            .inner
            .begin_with_options(options)
            .await
            .map_err(db_err)?;
        Ok(Transaction::new(inner, self.id))
    }

    /// Whether the connection is closed: by [`Connection::close`], or because
    /// the server ended it.
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Close the connection, returning it to the pool. Dropping does the same
    /// thing.
    pub async fn close(self) {
        self.inner.close().await;
    }
}

/// An open transaction. Rolls back on drop unless [`Transaction::commit`] is
/// called.
///
/// One begun on a [`Connection`] borrows it until the transaction ends.
pub struct Transaction<'c> {
    inner: postgres::Transaction,
    id: ConnId,
    conn: PhantomData<&'c mut Connection>,
}

impl Transaction<'_> {
    fn new(inner: postgres::Transaction, id: ConnId) -> Self {
        Self {
            inner,
            id,
            conn: PhantomData,
        }
    }

    /// Commit the transaction.
    pub async fn commit(self) -> Result<(), Error> {
        self.inner.commit().await.map_err(db_err)
    }

    /// Roll the transaction back explicitly. Dropping does the same thing.
    pub async fn rollback(self) -> Result<(), Error> {
        self.inner.rollback().await.map_err(db_err)
    }
}

/// Refuses options a transaction can't have: on a read-only connection, as
/// a read handle's are, `read_only(false)`.
fn check_options(options: &TransactionOptions, read_only: bool) -> Result<(), Error> {
    if read_only && options.read_only == Some(false) {
        return Err(Error::other(
            "a read handle's transactions are read-only: read_only(false) is not allowed",
        ));
    }
    Ok(())
}

/// What a [`TransactionBuilder`] begins its transaction on.
enum Target<'a> {
    /// A connection of its own, for a handle with the access.
    Database(&'a Database, CoreAccess),
    Connection(&'a mut Connection),
}

/// A builder for a transaction with its characteristics set, made by
/// `build_transaction`.
pub struct TransactionBuilder<'a> {
    target: Target<'a>,
    isolation_level: Option<IsolationLevel>,
    read_only: Option<bool>,
    deferrable: Option<bool>,
}

impl<'a> TransactionBuilder<'a> {
    fn new(target: Target<'a>) -> Self {
        Self {
            target,
            isolation_level: None,
            read_only: None,
            deferrable: None,
        }
    }

    /// Sets the isolation level of the transaction.
    pub fn isolation_level(mut self, isolation_level: IsolationLevel) -> Self {
        self.isolation_level = Some(isolation_level);
        self
    }

    /// Sets the access mode of the transaction.
    pub fn read_only(mut self, read_only: bool) -> Self {
        self.read_only = Some(read_only);
        self
    }

    /// Sets the deferrability of the transaction.
    ///
    /// It has an effect only on a transaction that is also `SERIALIZABLE` and
    /// `READ ONLY`.
    pub fn deferrable(mut self, deferrable: bool) -> Self {
        self.deferrable = Some(deferrable);
        self
    }

    /// Begins the transaction.
    ///
    /// On a read handle, or a connection one acquired, the transaction is
    /// read-only, and `read_only(false)` is an `InvalidArgument` error.
    pub async fn start(self) -> Result<Transaction<'a>, Error> {
        let options = self.options()?;
        match self.target {
            Target::Database(db, access) => db.begin(access, &options).await,
            Target::Connection(conn) => conn.begin(&options).await,
        }
    }

    fn options(&self) -> Result<TransactionOptions, Error> {
        let isolation = self
            .isolation_level
            .map(|level| match level {
                IsolationLevel::ReadUncommitted => Ok(CoreIsolationLevel::ReadUncommitted),
                IsolationLevel::ReadCommitted => Ok(CoreIsolationLevel::ReadCommitted),
                IsolationLevel::RepeatableRead => Ok(CoreIsolationLevel::RepeatableRead),
                IsolationLevel::Serializable => Ok(CoreIsolationLevel::Serializable),
                _ => Err(Error::other("unsupported isolation level")),
            })
            .transpose()?;
        Ok(TransactionOptions {
            isolation,
            read_only: self.read_only,
            deferrable: self.deferrable,
        })
    }
}

/// What a statement runs on.
#[derive(Clone, Copy)]
enum On<'a> {
    /// A connection of the pool, for a handle with the access.
    Database(&'a Database, CoreAccess),
    Connection(&'a Connection),
    Transaction(&'a postgres::Transaction, ConnId),
}

/// The client a statement runs on, for as long as it takes to send it.
enum Client<'a> {
    /// Taken from the pool, and returned to it when dropped.
    Pooled(postgres::PooledClient),
    Connection(postgres::ConnClient<'a>),
    Transaction(&'a postgres::Transaction),
}

impl Deref for Client<'_> {
    type Target = tokio_postgres::Client;

    fn deref(&self) -> &Self::Target {
        match self {
            Client::Pooled(client) => client,
            Client::Connection(client) => client,
            Client::Transaction(tx) => tx.client(),
        }
    }
}

impl Client<'_> {
    /// `query` prepared on the connection, which keeps it: see
    /// [`postgres::PooledClient::prepare_cached`].
    async fn prepare_cached(
        &self,
        query: &str,
    ) -> Result<tokio_postgres::Statement, tokio_postgres::Error> {
        match self {
            Client::Pooled(client) => client.prepare_cached(query).await,
            Client::Connection(client) => client.prepare_cached(query).await,
            Client::Transaction(tx) => tx.prepare_cached(query).await,
        }
    }

    /// Runs `query`'s statement with `run`, prepared as
    /// [`Self::prepare_cached`] does. Should the connection have kept one
    /// that proves stale, it is prepared again and run once more, unless in
    /// a transaction: see [`postgres::PooledClient::run_cached`].
    async fn run_cached<T, F, Fut>(&self, query: &str, run: F) -> Result<T, tokio_postgres::Error>
    where
        F: Fn(tokio_postgres::Statement) -> Fut,
        Fut: Future<Output = Result<T, tokio_postgres::Error>>,
    {
        match self {
            Client::Pooled(client) => client.run_cached(query, run).await,
            Client::Connection(client) => client.run_cached(query, run).await,
            Client::Transaction(tx) => tx.run_cached(query, run).await,
        }
    }

    /// Notes that running a statement failed with `err`, so that one the
    /// connection kept that proves stale is prepared again.
    fn statement_failed(&self, err: &tokio_postgres::Error) {
        match self {
            Client::Pooled(client) => client.statement_failed(err),
            Client::Connection(client) => client.statement_failed(err),
            Client::Transaction(tx) => tx.statement_failed(err),
        };
    }
}

impl<'a> On<'a> {
    /// The client to run `statement` on, told it will, so that one that may
    /// change the session's access mode has the next checkout set it again.
    async fn client(self, statement: &str) -> Result<Client<'a>, Error> {
        let client = match self {
            On::Database(db, access) => db.pool_for(access)?.client().await.map(Client::Pooled),
            On::Connection(conn) => conn.inner.client().await.map(Client::Connection),
            On::Transaction(tx, _) => Ok(Client::Transaction(tx)),
        }
        .map_err(db_err)?;
        match &client {
            Client::Pooled(client) => client.will_run(statement),
            Client::Connection(client) => client.will_run(statement),
            Client::Transaction(tx) => tx.will_run(statement),
        }
        Ok(client)
    }

    /// Starts the trace span of a query.
    fn span(self, query: &str) -> Result<QuerySpan, Error> {
        Ok(match self {
            On::Database(db, _) => db.pool()?.query_span(query),
            On::Connection(conn) => conn.inner.query_span(query),
            On::Transaction(tx, _) => tx.query_span(query),
        })
    }

    /// The connection prepared statements belong to, if this is one.
    fn conn(self) -> Option<ConnId> {
        match self {
            On::Database(..) => None,
            On::Connection(conn) => Some(conn.id),
            On::Transaction(_, id) => Some(id),
        }
    }
}

impl Database {
    fn on(&self) -> On<'_> {
        On::Database(self, CoreAccess::ReadWrite)
    }
}

impl DatabaseRef {
    fn on(&self) -> On<'_> {
        On::Database(self.db, self.access.core())
    }
}

impl Connection {
    fn on(&self) -> On<'_> {
        On::Connection(self)
    }
}

impl Transaction<'_> {
    fn on(&self) -> On<'_> {
        On::Transaction(&self.inner, self.id)
    }
}

/// The statement implementations, written once. Each runs under a query span.
mod ops {
    use super::*;

    /// The parameters of a statement, as `tokio_postgres` takes them.
    pub type Params<'a> = Vec<Param<&'a (dyn ToSql + Sync)>>;

    pub fn params<'a>(params: &[&'a (dyn ToSql + Sync)]) -> Params<'a> {
        params.iter().map(|p| Param(*p)).collect()
    }

    /// Ends `span` with the outcome of a query.
    fn finish<T>(span: QuerySpan, result: Result<T, Error>) -> Result<T, Error> {
        span.end(result.as_ref().err());
        result
    }

    /// The statement to run on `client`: a query string prepared there, or a
    /// statement the connection prepared earlier.
    async fn resolve(
        on: On<'_>,
        client: &Client<'_>,
        statement: StatementRef<'_>,
    ) -> Result<tokio_postgres::Statement, Error> {
        match statement {
            StatementRef::Query(query) => client.prepare_cached(query).await.map_err(db_err),
            StatementRef::Statement(statement) if on.conn() == Some(statement.conn) => {
                Ok(statement.inner.clone())
            }
            StatementRef::Statement(_) => Err(Error::other(
                "a prepared statement can only be used on the connection that prepared it, \
                 or in a transaction on that connection",
            )),
        }
    }

    /// Runs `statement` on `client` with `run`. A query runs on the statement
    /// the connection keeps for it, and should that one prove stale, as after
    /// a schema change made elsewhere, on one prepared again: unless in a
    /// transaction, which the failure has aborted. A statement the caller
    /// prepared runs as it is.
    async fn run_statement<T, F, Fut>(
        on: On<'_>,
        client: &Client<'_>,
        statement: StatementRef<'_>,
        run: F,
    ) -> Result<T, Error>
    where
        F: Fn(tokio_postgres::Statement) -> Fut,
        Fut: Future<Output = Result<T, tokio_postgres::Error>>,
    {
        match statement {
            StatementRef::Query(query) => client.run_cached(query, run).await.map_err(db_err),
            statement => {
                let statement = resolve(on, client, statement).await?;
                run(statement)
                    .await
                    .inspect_err(|err| client.statement_failed(err))
                    .map_err(db_err)
            }
        }
    }

    pub async fn query_raw<T, P, I>(
        on: On<'_>,
        statement: &T,
        params: I,
    ) -> Result<RowStream, Error>
    where
        T: ?Sized + ToStatement,
        P: BorrowToSql,
        I: IntoIterator<Item = P>,
        I::IntoIter: ExactSizeIterator,
    {
        let statement = statement.__convert();
        let span = on.span(statement.text())?;
        let result = async {
            let client = on.client(statement.text()).await?;
            // The parameters are an iterator, gone once sent: a statement
            // that proves stale fails, and the next run prepares it again.
            let statement = resolve(on, &client, statement).await?;
            client
                .query_raw(&statement, params.into_iter().map(Param))
                .await
                .inspect_err(|err| client.statement_failed(err))
                .map(RowStream::new)
                .map_err(db_err)
        }
        .await;
        finish(span, result)
    }

    /// `query_raw`, for parameters already converted.
    async fn query_stream(
        on: On<'_>,
        statement: StatementRef<'_>,
        params: Params<'_>,
    ) -> Result<RowStream, Error> {
        let span = on.span(statement.text())?;
        let result = async {
            let client = &on.client(statement.text()).await?;
            let params = &params;
            run_statement(on, client, statement, |statement| async move {
                let params = params.iter().map(|p| Param(p.0));
                client.query_raw(&statement, params).await
            })
            .await
            .map(RowStream::new)
        }
        .await;
        finish(span, result)
    }

    async fn collect(mut stream: RowStream) -> Result<Vec<Row>, Error> {
        let mut rows = Vec::new();
        while let Some(row) = stream.next().await {
            rows.push(row?);
        }
        Ok(rows)
    }

    pub async fn query(
        on: On<'_>,
        statement: StatementRef<'_>,
        params: Params<'_>,
    ) -> Result<Vec<Row>, Error> {
        collect(query_stream(on, statement, params).await?).await
    }

    pub async fn query_opt(
        on: On<'_>,
        statement: StatementRef<'_>,
        params: Params<'_>,
    ) -> Result<Option<Row>, Error> {
        let mut stream = query_stream(on, statement, params).await?;
        let Some(first) = stream.next().await.transpose()? else {
            return Ok(None);
        };
        if stream.next().await.transpose()?.is_some() {
            return Err(Error::TooManyRows);
        }
        Ok(Some(first))
    }

    pub async fn query_one(
        on: On<'_>,
        statement: StatementRef<'_>,
        params: Params<'_>,
    ) -> Result<Row, Error> {
        query_opt(on, statement, params).await?.ok_or(Error::NoRows)
    }

    pub async fn query_typed_raw<P, I>(
        on: On<'_>,
        query: &str,
        params: I,
    ) -> Result<RowStream, Error>
    where
        P: BorrowToSql,
        I: IntoIterator<Item = (P, Type)>,
    {
        let span = on.span(query)?;
        let result = async {
            let client = on.client(query).await?;
            client
                .query_typed_raw(query, params.into_iter().map(|(p, ty)| (Param(p), ty)))
                .await
                .map(RowStream::new)
                .map_err(db_err)
        }
        .await;
        finish(span, result)
    }

    pub async fn query_typed(
        on: On<'_>,
        query: &str,
        params: Vec<(Param<&(dyn ToSql + Sync)>, Type)>,
    ) -> Result<Vec<Row>, Error> {
        let span = on.span(query)?;
        let result = async {
            let client = on.client(query).await?;
            client
                .query_typed_raw(query, params)
                .await
                .map(RowStream::new)
                .map_err(db_err)
        }
        .await;
        collect(finish(span, result)?).await
    }

    pub async fn execute_raw<T, P, I>(on: On<'_>, statement: &T, params: I) -> Result<u64, Error>
    where
        T: ?Sized + ToStatement,
        P: BorrowToSql,
        I: IntoIterator<Item = P>,
        I::IntoIter: ExactSizeIterator,
    {
        let statement = statement.__convert();
        let span = on.span(statement.text())?;
        let result = async {
            let client = on.client(statement.text()).await?;
            // As `query_raw`: a stale statement fails once.
            let statement = resolve(on, &client, statement).await?;
            client
                .execute_raw(&statement, params.into_iter().map(Param))
                .await
                .inspect_err(|err| client.statement_failed(err))
                .map_err(db_err)
        }
        .await;
        finish(span, result)
    }

    pub async fn execute(
        on: On<'_>,
        statement: StatementRef<'_>,
        params: Params<'_>,
    ) -> Result<u64, Error> {
        let span = on.span(statement.text())?;
        let result = async {
            let client = &on.client(statement.text()).await?;
            let params = &params;
            run_statement(on, client, statement, |statement| async move {
                let params = params.iter().map(|p| Param(p.0));
                client.execute_raw(&statement, params).await
            })
            .await
        }
        .await;
        finish(span, result)
    }

    pub async fn simple_query(on: On<'_>, query: &str) -> Result<Vec<SimpleQueryMessage>, Error> {
        let span = on.span(query)?;
        let result = async {
            let client = on.client(query).await?;
            client.simple_query(query).await.map_err(db_err)
        }
        .await;
        finish(span, result)
    }

    pub async fn batch_execute(on: On<'_>, query: &str) -> Result<(), Error> {
        let span = on.span(query)?;
        let result = async {
            let client = on.client(query).await?;
            client.batch_execute(query).await.map_err(db_err)
        }
        .await;
        finish(span, result)
    }

    pub async fn prepare(on: On<'_>, query: &str, types: &[Type]) -> Result<Statement, Error> {
        let conn = on.conn().expect("only a connection prepares statements");
        let client = on.client(query).await?;
        let inner = client.prepare_typed(query, types).await.map_err(db_err)?;
        Ok(Statement {
            inner,
            conn,
            query: query.into(),
        })
    }

    pub async fn copy_in<U>(on: On<'_>, statement: StatementRef<'_>) -> Result<CopyInSink<U>, Error>
    where
        U: Buf + 'static + Send,
    {
        let span = on.span(statement.text())?;
        let result = async {
            let client = on.client(statement.text()).await?;
            let statement = resolve(on, &client, statement).await?;
            client.copy_in(&statement).await.map_err(db_err)
        }
        .await;
        finish(span, result)
    }

    pub async fn copy_out(on: On<'_>, statement: StatementRef<'_>) -> Result<CopyOutStream, Error> {
        let span = on.span(statement.text())?;
        let result = async {
            let client = on.client(statement.text()).await?;
            let statement = resolve(on, &client, statement).await?;
            client.copy_out(&statement).await.map_err(db_err)
        }
        .await;
        finish(span, result)
    }
}

/// A type that can execute Postgres queries: [`DatabaseRef`], [`Transaction`],
/// or [`Connection`].
///
/// Accept `&impl Queryable` in helper functions so they work with databases,
/// transactions, and acquired connections alike. [`Database`] itself does not
/// implement `Queryable`; pass a [`DatabaseRef`] with the required privileges
/// instead.
pub trait Queryable: Send + Sync {
    /// See [`Database::execute`].
    fn execute<T>(
        &self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> impl Future<Output = Result<u64, Error>> + Send
    where
        T: ?Sized + ToStatement;

    /// See [`Database::execute_raw`].
    fn execute_raw<T, P, I>(
        &self,
        statement: &T,
        params: I,
    ) -> impl Future<Output = Result<u64, Error>> + Send
    where
        T: ?Sized + ToStatement,
        P: BorrowToSql + Send,
        I: IntoIterator<Item = P> + Send,
        I::IntoIter: ExactSizeIterator + Send;

    /// See [`Database::query`].
    fn query<T>(
        &self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> impl Future<Output = Result<Vec<Row>, Error>> + Send
    where
        T: ?Sized + ToStatement;

    /// See [`Database::query_one`].
    fn query_one<T>(
        &self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> impl Future<Output = Result<Row, Error>> + Send
    where
        T: ?Sized + ToStatement;

    /// See [`Database::query_opt`].
    fn query_opt<T>(
        &self,
        statement: &T,
        params: &[&(dyn ToSql + Sync)],
    ) -> impl Future<Output = Result<Option<Row>, Error>> + Send
    where
        T: ?Sized + ToStatement;

    /// See [`Database::query_raw`].
    fn query_raw<T, P, I>(
        &self,
        statement: &T,
        params: I,
    ) -> impl Future<Output = Result<RowStream, Error>> + Send
    where
        T: ?Sized + ToStatement,
        P: BorrowToSql + Send,
        I: IntoIterator<Item = P> + Send,
        I::IntoIter: ExactSizeIterator + Send;

    /// See [`Database::query_typed`].
    fn query_typed(
        &self,
        query: &str,
        params: &[(&(dyn ToSql + Sync), Type)],
    ) -> impl Future<Output = Result<Vec<Row>, Error>> + Send;

    /// See [`Database::query_typed_raw`].
    fn query_typed_raw<P, I>(
        &self,
        query: &str,
        params: I,
    ) -> impl Future<Output = Result<RowStream, Error>> + Send
    where
        P: BorrowToSql + Send,
        I: IntoIterator<Item = (P, Type)> + Send,
        I::IntoIter: Send;

    /// See [`Database::simple_query`].
    fn simple_query(
        &self,
        query: &str,
    ) -> impl Future<Output = Result<Vec<SimpleQueryMessage>, Error>> + Send;

    /// See [`Database::batch_execute`].
    fn batch_execute(&self, query: &str) -> impl Future<Output = Result<(), Error>> + Send;
}

/// The query methods, on each type queries run on. Documented once, on
/// [`Database`]; the others refer there.
macro_rules! query_methods {
    ($ty:ty) => {
        impl $ty {
            /// Executes a statement, returning the resulting rows.
            ///
            /// A statement may contain parameters, written `$1`, `$2`, … and
            /// given in `params`. That is the way to pass values: it keeps
            /// them out of the SQL text.
            ///
            /// ```ignore
            /// for row in DB.query("SELECT name FROM users WHERE age > $1", &[&18]).await? {
            ///     let name: String = row.get("name");
            /// }
            /// ```
            pub async fn query<T>(
                &self,
                statement: &T,
                params: &[&(dyn ToSql + Sync)],
            ) -> Result<Vec<Row>, Error>
            where
                T: ?Sized + ToStatement,
            {
                ops::query(self.on(), statement.__convert(), ops::params(params)).await
            }

            /// Executes a statement which returns a single row, returning it.
            ///
            /// Returns an error if the query does not return exactly one row.
            pub async fn query_one<T>(
                &self,
                statement: &T,
                params: &[&(dyn ToSql + Sync)],
            ) -> Result<Row, Error>
            where
                T: ?Sized + ToStatement,
            {
                ops::query_one(self.on(), statement.__convert(), ops::params(params)).await
            }

            /// Executes a statement which returns zero or one rows, returning
            /// it.
            ///
            /// Returns an error if the query returns more than one row.
            pub async fn query_opt<T>(
                &self,
                statement: &T,
                params: &[&(dyn ToSql + Sync)],
            ) -> Result<Option<Row>, Error>
            where
                T: ?Sized + ToStatement,
            {
                ops::query_opt(self.on(), statement.__convert(), ops::params(params)).await
            }

            /// The maximally flexible version of `query`: the parameters are
            /// an iterator, and the rows come as a stream rather than
            /// collected.
            pub async fn query_raw<T, P, I>(
                &self,
                statement: &T,
                params: I,
            ) -> Result<RowStream, Error>
            where
                T: ?Sized + ToStatement,
                P: BorrowToSql,
                I: IntoIterator<Item = P>,
                I::IntoIter: ExactSizeIterator,
            {
                ops::query_raw(self.on(), statement, params).await
            }

            /// Like `query`, but with the types of the parameters given, so
            /// the query needs no round trip to prepare it.
            pub async fn query_typed(
                &self,
                query: &str,
                params: &[(&(dyn ToSql + Sync), Type)],
            ) -> Result<Vec<Row>, Error> {
                let params = params
                    .iter()
                    .map(|(p, ty)| (Param(*p), ty.clone()))
                    .collect();
                ops::query_typed(self.on(), query, params).await
            }

            /// The maximally flexible version of `query_typed`.
            pub async fn query_typed_raw<P, I>(
                &self,
                query: &str,
                params: I,
            ) -> Result<RowStream, Error>
            where
                P: BorrowToSql,
                I: IntoIterator<Item = (P, Type)>,
            {
                ops::query_typed_raw(self.on(), query, params).await
            }

            /// Executes a statement, returning the number of rows modified.
            ///
            /// If the statement does not modify any rows (e.g. `SELECT`), 0
            /// is returned.
            pub async fn execute<T>(
                &self,
                statement: &T,
                params: &[&(dyn ToSql + Sync)],
            ) -> Result<u64, Error>
            where
                T: ?Sized + ToStatement,
            {
                ops::execute(self.on(), statement.__convert(), ops::params(params)).await
            }

            /// The maximally flexible version of `execute`.
            pub async fn execute_raw<T, P, I>(&self, statement: &T, params: I) -> Result<u64, Error>
            where
                T: ?Sized + ToStatement,
                P: BorrowToSql,
                I: IntoIterator<Item = P>,
                I::IntoIter: ExactSizeIterator,
            {
                ops::execute_raw(self.on(), statement, params).await
            }

            /// Executes a sequence of SQL statements using the simple query
            /// protocol, returning the resulting rows, with every value as
            /// text.
            ///
            /// The statements, separated by semicolons, take no parameters:
            /// never build the query from untrusted input.
            pub async fn simple_query(
                &self,
                query: &str,
            ) -> Result<Vec<SimpleQueryMessage>, Error> {
                ops::simple_query(self.on(), query).await
            }

            /// Executes a sequence of SQL statements using the simple query
            /// protocol, stopping at the first error.
            ///
            /// The statements, separated by semicolons, take no parameters:
            /// never build the query from untrusted input.
            pub async fn batch_execute(&self, query: &str) -> Result<(), Error> {
                ops::batch_execute(self.on(), query).await
            }
        }
    };
}

/// [`Queryable`], for a type with the [`query_methods!`].
macro_rules! queryable {
    ($ty:ty) => {
        impl Queryable for $ty {
            fn execute<T>(
                &self,
                statement: &T,
                params: &[&(dyn ToSql + Sync)],
            ) -> impl Future<Output = Result<u64, Error>> + Send
            where
                T: ?Sized + ToStatement,
            {
                <$ty>::execute(self, statement, params)
            }

            fn execute_raw<T, P, I>(
                &self,
                statement: &T,
                params: I,
            ) -> impl Future<Output = Result<u64, Error>> + Send
            where
                T: ?Sized + ToStatement,
                P: BorrowToSql + Send,
                I: IntoIterator<Item = P> + Send,
                I::IntoIter: ExactSizeIterator + Send,
            {
                <$ty>::execute_raw(self, statement, params)
            }

            fn query<T>(
                &self,
                statement: &T,
                params: &[&(dyn ToSql + Sync)],
            ) -> impl Future<Output = Result<Vec<Row>, Error>> + Send
            where
                T: ?Sized + ToStatement,
            {
                <$ty>::query(self, statement, params)
            }

            fn query_one<T>(
                &self,
                statement: &T,
                params: &[&(dyn ToSql + Sync)],
            ) -> impl Future<Output = Result<Row, Error>> + Send
            where
                T: ?Sized + ToStatement,
            {
                <$ty>::query_one(self, statement, params)
            }

            fn query_opt<T>(
                &self,
                statement: &T,
                params: &[&(dyn ToSql + Sync)],
            ) -> impl Future<Output = Result<Option<Row>, Error>> + Send
            where
                T: ?Sized + ToStatement,
            {
                <$ty>::query_opt(self, statement, params)
            }

            fn query_raw<T, P, I>(
                &self,
                statement: &T,
                params: I,
            ) -> impl Future<Output = Result<RowStream, Error>> + Send
            where
                T: ?Sized + ToStatement,
                P: BorrowToSql + Send,
                I: IntoIterator<Item = P> + Send,
                I::IntoIter: ExactSizeIterator + Send,
            {
                <$ty>::query_raw(self, statement, params)
            }

            fn query_typed(
                &self,
                query: &str,
                params: &[(&(dyn ToSql + Sync), Type)],
            ) -> impl Future<Output = Result<Vec<Row>, Error>> + Send {
                <$ty>::query_typed(self, query, params)
            }

            fn query_typed_raw<P, I>(
                &self,
                query: &str,
                params: I,
            ) -> impl Future<Output = Result<RowStream, Error>> + Send
            where
                P: BorrowToSql + Send,
                I: IntoIterator<Item = (P, Type)> + Send,
                I::IntoIter: Send,
            {
                <$ty>::query_typed_raw(self, query, params)
            }

            fn simple_query(
                &self,
                query: &str,
            ) -> impl Future<Output = Result<Vec<SimpleQueryMessage>, Error>> + Send {
                <$ty>::simple_query(self, query)
            }

            fn batch_execute(&self, query: &str) -> impl Future<Output = Result<(), Error>> + Send {
                <$ty>::batch_execute(self, query)
            }
        }
    };
}

/// What needs a connection of its own, on the types that are one.
macro_rules! connection_methods {
    ($ty:ty) => {
        impl $ty {
            /// Creates a new prepared statement.
            ///
            /// A prepared statement is parsed and planned once, and can then
            /// be run repeatedly, with different parameters each time. It
            /// belongs to this connection, and can only be used on it.
            pub async fn prepare(&self, query: &str) -> Result<Statement, Error> {
                ops::prepare(self.on(), query, &[]).await
            }

            /// Like `prepare`, but with the types of the statement's
            /// parameters given, rather than left to Postgres to infer.
            pub async fn prepare_typed(
                &self,
                query: &str,
                parameter_types: &[Type],
            ) -> Result<Statement, Error> {
                ops::prepare(self.on(), query, parameter_types).await
            }

            /// Executes a `COPY FROM STDIN` statement, returning a sink to
            /// write the copy data to.
            ///
            /// The copy is aborted if the sink is dropped without being
            /// finished.
            pub async fn copy_in<T, U>(&self, statement: &T) -> Result<CopyInSink<U>, Error>
            where
                T: ?Sized + ToStatement,
                U: Buf + 'static + Send,
            {
                ops::copy_in(self.on(), statement.__convert()).await
            }

            /// Executes a `COPY TO STDOUT` statement, returning a stream of
            /// the resulting data.
            pub async fn copy_out<T>(&self, statement: &T) -> Result<CopyOutStream, Error>
            where
                T: ?Sized + ToStatement,
            {
                ops::copy_out(self.on(), statement.__convert()).await
            }
        }
    };
}

query_methods!(Database);
query_methods!(DatabaseRef);
query_methods!(Connection);
query_methods!(Transaction<'_>);

queryable!(DatabaseRef);
queryable!(Connection);
queryable!(Transaction<'_>);

connection_methods!(Connection);
connection_methods!(Transaction<'_>);

/// Errors returned by Postgres operations. See the [module docs](self#errors).
///
/// Does not convert automatically into [`encore::Error`](crate::Error); map it
/// to the appropriate error code at API boundaries.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An error reported by Postgres, or a connection failure
    /// ([`ErrorCode::ConnectionFailure`], SQLSTATE `08001`).
    #[error(transparent)]
    Database(#[from] DatabaseError),
    /// `query_one` returned no rows.
    #[error("query returned no rows")]
    NoRows,
    /// `query_one` or `query_opt` returned more than one row.
    #[error("query returned more than one row")]
    TooManyRows,
    /// A client-side error, such as a parameter type mismatch, requesting a
    /// read-write transaction on a read handle, or failing to decode a value.
    #[error(transparent)]
    Other(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    /// The error the database reported, or the failure to reach it; `None`
    /// for the other kinds.
    pub fn database_error(&self) -> Option<&DatabaseError> {
        match self {
            Error::Database(err) => Some(err),
            _ => None,
        }
    }

    /// An [`Error::Other`] with `message`.
    fn other(message: impl Into<String>) -> Self {
        Error::Other(message.into().into())
    }
}

/// `err` as this module's error: a [`DatabaseError`] if the database
/// reported it or could not be reached, and otherwise [`Error::Other`].
fn db_err(err: impl Into<DbFailure>) -> Error {
    match err.into() {
        DbFailure::Client(err) => match DatabaseError::from_client_error(&err) {
            Some(db) => db.into(),
            None => Error::Other(Box::new(err)),
        },
        DbFailure::Core(err) => match err.database_error() {
            Some(db) => db.into(),
            None => Error::other(err.to_string()),
        },
        // A database that is not configured, or whose pool could not be
        // built, can't be reached.
        DbFailure::Config(err) => DatabaseError::connection_failure(format!("{err:#}")).into(),
    }
}

/// `err`, from setting up the current test's instance of a database under
/// `encore test`, as this module's error.
fn test_err(err: crate::Error) -> Error {
    Error::Other(Box::new(err))
}

/// An error a database operation failed with, of the kinds [`db_err`] reads.
enum DbFailure {
    Client(tokio_postgres::Error),
    Core(postgres::Error),
    Config(anyhow::Error),
}

impl From<tokio_postgres::Error> for DbFailure {
    fn from(err: tokio_postgres::Error) -> Self {
        DbFailure::Client(err)
    }
}

impl From<postgres::Error> for DbFailure {
    fn from(err: postgres::Error) -> Self {
        DbFailure::Core(err)
    }
}

impl From<anyhow::Error> for DbFailure {
    fn from(err: anyhow::Error) -> Self {
        DbFailure::Config(err)
    }
}
