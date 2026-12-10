//! Native Postgres handles and streaming cursors for the Python SDK.
//!
//! Python's Queryable interface delegates to these handles. Cursors retain their
//! connection or transaction until they are exhausted, closed, or destroyed.

use std::collections::HashMap;
use std::sync::Arc;

use encore_sdk_core::EncoreName;
use encore_sdk_core::postgres::{
    Access, Connection, Cursor, Database, IsolationLevel, Pool, RowValue, Transaction,
    TransactionOptions,
};
use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt as _;
use encore_sdk_core::test_scope::TestScope;
use futures::FutureExt as _;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use tokio::sync::{Mutex, OnceCell, OwnedMutexGuard};

use crate::aio::future_into_py;
use crate::error::{pg_to_pyerr, to_pyerr};
use crate::pvalue::{py_to_rowvalue, rowvalue_to_py};
use crate::telemetry::parent_context;
use crate::test_scope::scope_err;

type ConnectionLease = OwnedMutexGuard<Option<Connection>>;
type TransactionLease = OwnedMutexGuard<Option<TransactionState>>;

struct TransactionState {
    // Drop the transaction (queuing rollback) before releasing its connection.
    tx: Transaction,
    connection: Option<ConnectionLease>,
}

#[derive(Clone)]
enum Target {
    Pool(Arc<DatabasePool>),
    Connection(Arc<Mutex<Option<Connection>>>),
    Transaction(Arc<Mutex<Option<TransactionState>>>),
}

/// A native database, connection, or transaction handle.
///
/// Python's public wrappers expose the operations appropriate to each handle.
/// Query cursors retain exclusive use of a connection or transaction until they
/// are exhausted or closed.
#[pyclass]
pub struct PostgresHandle {
    target: Target,
}

impl PostgresHandle {
    /// The database's read-write handle.
    pub fn new(db: Arc<dyn Database>) -> Self {
        Self::pool(Source::Database(db))
    }

    /// A test's read-write handle on its instance of the database `name`,
    /// which the scope provisions when the handle is first used.
    pub fn for_test(scope: Arc<TestScope>, name: EncoreName) -> Self {
        Self::pool(Source::Test(scope, name))
    }

    fn pool(source: Source) -> Self {
        Self {
            target: Target::Pool(Arc::new(DatabasePool {
                source,
                shared: Arc::new(OnceCell::new()),
                access: Access::ReadWrite,
                pool: OnceCell::new(),
            })),
        }
    }
}

/// What a database handle may do, which decides the connections its statements
/// run on.
///
/// ReadWrite is a write or admin handle's. Read and ReadPrimary run on read-only
/// connections, from a read replica if the database has a read-only pool on one
/// (for Read) and otherwise from the primary.
#[pyclass(eq, eq_int, from_py_object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostgresAccess {
    ReadWrite,
    Read,
    ReadPrimary,
}

impl From<PostgresAccess> for Access {
    fn from(access: PostgresAccess) -> Self {
        match access {
            PostgresAccess::ReadWrite => Self::ReadWrite,
            PostgresAccess::Read => Self::Read,
            PostgresAccess::ReadPrimary => Self::ReadPrimary,
        }
    }
}

/// Where a database handle's pool comes from.
#[derive(Clone)]
enum Source {
    /// The app's database, which makes it.
    Database(Arc<dyn Database>),
    /// A test's instance of the database of this name, which its scope
    /// provisions and pools.
    Test(Arc<TestScope>, EncoreName),
}

impl Source {
    async fn pool(&self) -> PyResult<Pool> {
        match self {
            Self::Database(db) => db.pool().map_err(to_pyerr),
            Self::Test(scope, name) => {
                let (scope, name) = (scope.clone(), name.clone());
                // Provisioning waits on the daemon.
                tokio::task::spawn_blocking(move || scope.database(&name))
                    .await
                    .map_err(to_pyerr)?
                    .map(|pool| Pool::clone(&pool))
                    .map_err(scope_err)
            }
        }
    }

    fn proxy_conn_string(&self, access: Access) -> PyResult<String> {
        match self {
            Self::Database(db) => Ok(db.proxy_conn_string(access)),
            Self::Test(scope, name) => {
                // The test's first use provisions its instance, whose pool is
                // made in a Tokio context: a sync caller, such as Django
                // connecting, is in none.
                let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
                scope.connection_string(name, access).map_err(scope_err)
            }
        }
    }
}

/// A database handle's pool: the shared pool the database made, viewed for the
/// handle's access. See [`Pool::with_access`].
struct DatabasePool {
    source: Source,
    /// The pool the database made, shared by the handles made from one another.
    shared: Arc<OnceCell<Pool>>,
    access: Access,
    /// The shared pool's view for `access`, made when the handle first needs it.
    pool: OnceCell<Pool>,
}

impl DatabasePool {
    async fn get(&self) -> PyResult<&Pool> {
        self.pool
            .get_or_try_init(|| async {
                let shared = self.shared.get_or_try_init(|| self.source.pool()).await?;
                shared.with_access(self.access).map_err(pg_to_pyerr)
            })
            .await
    }
}

impl Target {
    async fn query(&self, sql: &str, values: Vec<RowValue>) -> PyResult<QueryState> {
        match self {
            Self::Pool(pool) => {
                let conn = pool
                    .get()
                    .await?
                    .acquire()
                    .await
                    .map_err(|e| pg_to_pyerr(e.into()))?;
                let cursor = conn.query_raw(sql, values).await.map_err(pg_to_pyerr)?;
                Ok(QueryState::new(cursor, CursorOwner::Pool(conn)))
            }
            Self::Connection(handle) => {
                let lease = handle.clone().try_lock_owned().map_err(|_| busy())?;
                let conn = lease.as_ref().ok_or_else(closed)?;
                let cursor = conn.query_raw(sql, values).await.map_err(pg_to_pyerr)?;
                Ok(QueryState::new(cursor, CursorOwner::Connection(lease)))
            }
            Self::Transaction(handle) => {
                let lease = handle.clone().try_lock_owned().map_err(|_| busy())?;
                let tx = &lease.as_ref().ok_or_else(closed)?.tx;
                let cursor = tx.query_raw(sql, values).await.map_err(pg_to_pyerr)?;
                Ok(QueryState::new(cursor, CursorOwner::Transaction(lease)))
            }
        }
    }
}

#[pymethods]
impl PostgresHandle {
    /// Return a handle to the database for an access level, sharing its pool.
    ///
    /// Requires a database handle. A read handle runs on read-only connections:
    /// a statement that writes fails with SQLSTATE 25006 (read_only_sql_transaction),
    /// and the transactions it begins, and those of the connections it acquires,
    /// are read-only.
    ///
    /// Args:
    ///     access: What the handle may do.
    ///
    /// Returns:
    ///     A database handle whose statements run with the access.
    ///
    /// Raises:
    ///     EncoreError: The handle is not a database handle.
    #[pyo3(signature = (access) -> "PostgresHandle")]
    fn with_access(&self, access: PostgresAccess) -> PyResult<PostgresHandle> {
        let Target::Pool(pool) = &self.target else {
            return Err(to_pyerr("only a database has access levels"));
        };
        Ok(PostgresHandle {
            target: Target::Pool(Arc::new(DatabasePool {
                source: pool.source.clone(),
                shared: pool.shared.clone(),
                access: access.into(),
                pool: OnceCell::new(),
            })),
        })
    }

    /// Return the database's proxy connection string for the handle's access.
    ///
    /// Requires a database handle. A read handle's connects as its statements
    /// run: through the database's read-only pool, as that pool's role, if
    /// they would run on it, and otherwise to the primary. Either way its
    /// session is read-only (default_transaction_read_only is on), so a write
    /// fails with SQLSTATE 25006 until SQL on it turns that off.
    ///
    /// Returns:
    ///     The URL for connecting to the database through the local proxy.
    #[pyo3(signature = () -> "str")]
    fn conn_string(&self, py: Python<'_>) -> PyResult<String> {
        match &self.target {
            // A test's provisions its instance, which waits on the daemon.
            Target::Pool(pool) => py.detach(|| pool.source.proxy_conn_string(pool.access)),
            _ => Err(to_pyerr("only a database has a connection string")),
        }
    }

    /// Start a query and return an awaitable cursor.
    ///
    /// Connection and transaction handles must be open and have no active operation
    /// or cursor.
    ///
    /// Args:
    ///     sql: A SQL statement with positional placeholders such as $1 and $2.
    ///     params: Values bound to the placeholders in order.
    ///     source: Encoded parent tracing context, or None when no context is active.
    ///
    /// Returns:
    ///     An awaitable that produces a PostgresCursor. Exhaust or close the cursor
    ///     before reusing its connection or transaction.
    ///
    /// Raises:
    ///     DatabaseError: The database cannot be reached or fails the query.
    ///     EncoreError: The query can't run, such as for a parameter of a type
    ///         Postgres can't take, or the handle is busy or closed.
    #[pyo3(signature = (sql, params, source=None) -> "typing.Awaitable[PostgresCursor]")]
    fn query<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        params: Vec<Bound<'py, PyAny>>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let values = to_row_values(&params)?;
        let target = self.target.clone();
        let parent = parent_context(source);
        future_into_py(
            py,
            async move {
                let state = target.query(&sql, values).await?;
                Ok(PostgresCursor {
                    state: Arc::new(Mutex::new(Some(state))),
                })
            }
            .with_context(parent),
        )
    }

    /// Execute a statement and return an awaitable affected-row count.
    ///
    /// Connection and transaction handles must be open and have no active operation
    /// or cursor.
    ///
    /// Args:
    ///     sql: A SQL statement with positional placeholders such as $1 and $2.
    ///     params: Values bound to the placeholders in order.
    ///     source: Encoded parent tracing context, or None when no context is active.
    ///
    /// Returns:
    ///     An awaitable that produces the affected-row count reported by Postgres.
    ///     Any rows returned by the statement are discarded.
    ///
    /// Raises:
    ///     DatabaseError: The database cannot be reached or fails the statement.
    ///     EncoreError: The statement can't run, such as for a parameter of a type
    ///         Postgres can't take, or the handle is busy or closed.
    #[pyo3(signature = (sql, params, source=None) -> "typing.Awaitable[int]")]
    fn exec<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        params: Vec<Bound<'py, PyAny>>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let values = to_row_values(&params)?;
        let target = self.target.clone();
        let parent = parent_context(source);
        future_into_py(
            py,
            async move {
                let mut state = target.query(&sql, values).await?;
                while let Some(row) = state.cursor.next().await {
                    row.map_err(|e| pg_to_pyerr(e.into()))?;
                }
                state
                    .cursor
                    .rows_affected()
                    .ok_or_else(|| to_pyerr("missing query completion"))
            }
            .with_context(parent),
        )
    }

    /// Begin a transaction on a database or acquired connection.
    ///
    /// Requires a database handle or an open connection with no active operation,
    /// transaction, or cursor.
    ///
    /// Args:
    ///     source: Encoded parent tracing context, or None when no context is active.
    ///     isolation: The isolation level: "read_committed", "repeatable_read"
    ///         or "serializable". None is the database's default.
    ///     read_only: Whether the transaction is read-only. None is the
    ///         database's default; a read handle's transactions are read-only.
    ///     deferrable: Whether a serializable, read-only transaction waits until
    ///         it can run without serialization failures. None is the default.
    ///
    /// Returns:
    ///     An awaitable that produces a transaction handle. A transaction on an
    ///     acquired connection retains exclusive use of it until completion.
    ///
    /// Raises:
    ///     DatabaseError: The database cannot be reached or fails to begin the transaction.
    ///     EncoreError: The handle is busy, closed, or a transaction.
    ///     ValueError: The isolation level is unknown.
    ///     TypeError: read_only is False on a read handle.
    #[pyo3(
        signature = (source=None, isolation=None, read_only=None, deferrable=None)
            -> "typing.Awaitable[PostgresHandle]"
    )]
    fn begin<'py>(
        &self,
        py: Python<'py>,
        source: Option<&[u8]>,
        isolation: Option<&str>,
        read_only: Option<bool>,
        deferrable: Option<bool>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = TransactionOptions {
            isolation: isolation.map(parse_isolation).transpose()?,
            read_only,
            deferrable,
        };
        let target = self.target.clone();
        let parent = parent_context(source);
        future_into_py(
            py,
            async move {
                let state = match target {
                    Target::Pool(pool) => {
                        let pool = pool.get().await?;
                        check_read_only(&options, pool.is_read_only())?;
                        TransactionState {
                            tx: pool
                                .begin_with_options(&options)
                                .await
                                .map_err(pg_to_pyerr)?,
                            connection: None,
                        }
                    }
                    Target::Connection(handle) => {
                        let lease = handle.try_lock_owned().map_err(|_| busy())?;
                        let conn = lease.as_ref().ok_or_else(closed)?;
                        check_read_only(&options, conn.is_read_only())?;
                        let tx = conn
                            .begin_with_options(&options)
                            .await
                            .map_err(pg_to_pyerr)?;
                        TransactionState {
                            tx,
                            connection: Some(lease),
                        }
                    }
                    Target::Transaction(_) => {
                        return Err(to_pyerr("nested transactions are not supported"));
                    }
                };
                Ok(PostgresHandle {
                    target: Target::Transaction(Arc::new(Mutex::new(Some(state)))),
                })
            }
            .with_context(parent),
        )
    }

    /// Acquire a connection from a database's pool.
    ///
    /// Requires a database handle.
    ///
    /// Args:
    ///     source: Encoded parent tracing context, or None when no context is active.
    ///
    /// Returns:
    ///     An awaitable that produces a connection handle. Close the handle to return
    ///     the connection to its pool.
    ///
    /// Raises:
    ///     DatabaseError: The database cannot be reached.
    ///     EncoreError: The handle is not a database handle.
    #[pyo3(signature = (source=None) -> "typing.Awaitable[PostgresHandle]")]
    fn acquire<'py>(&self, py: Python<'py>, source: Option<&[u8]>) -> PyResult<Bound<'py, PyAny>> {
        let target = self.target.clone();
        let parent = parent_context(source);
        future_into_py(
            py,
            async move {
                let Target::Pool(pool) = target else {
                    return Err(to_pyerr("only a database can acquire a connection"));
                };
                let conn = pool
                    .get()
                    .await?
                    .acquire()
                    .await
                    .map_err(|e| pg_to_pyerr(e.into()))?;
                Ok(PostgresHandle {
                    target: Target::Connection(Arc::new(Mutex::new(Some(conn)))),
                })
            }
            .with_context(parent),
        )
    }

    /// Commit a transaction and consume its handle.
    ///
    /// Requires an open transaction with no active operation or cursor.
    /// Once completion starts, cancelling the await does not interrupt completion.
    /// Any borrowed connection stays unavailable until completion finishes.
    ///
    /// Returns:
    ///     An awaitable that completes when Postgres finishes committing.
    ///
    /// Raises:
    ///     DatabaseError: The database fails to commit.
    ///     EncoreError: The handle is busy or not an open transaction.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn commit<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.finish(py, true)
    }

    /// Roll back a transaction and consume its handle.
    ///
    /// Requires an open transaction with no active operation or cursor.
    /// Once completion starts, cancelling the await does not interrupt completion.
    /// Any borrowed connection stays unavailable until completion finishes.
    ///
    /// Returns:
    ///     An awaitable that completes when Postgres finishes rolling back.
    ///
    /// Raises:
    ///     DatabaseError: The database fails to roll back.
    ///     EncoreError: The handle is busy or not an open transaction.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn rollback<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.finish(py, false)
    }

    /// Close an acquired connection and return it to the pool.
    ///
    /// Requires a connection handle with no active operation, transaction, or cursor.
    ///
    /// Returns:
    ///     An awaitable that completes when the connection is returned. Repeated
    ///     closes on a connection handle have no effect.

    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let target = self.target.clone();
        future_into_py(py, async move {
            let Target::Connection(handle) = target else {
                return Err(to_pyerr("only an acquired connection can be closed"));
            };
            let conn = handle.try_lock().map_err(|_| busy())?.take();
            if let Some(conn) = conn {
                conn.close().await;
            }
            Ok(())
        })
    }

    /// Return whether this connection or transaction handle was consumed.
    ///
    /// Returns:
    ///     True if the handle has been closed or transaction completion has started.
    ///     Returns False for database handles and handles that are currently borrowed.
    #[pyo3(signature = () -> "bool")]
    fn is_closed(&self) -> bool {
        match &self.target {
            Target::Pool(_) => false,
            Target::Connection(handle) => handle.try_lock().is_ok_and(|state| state.is_none()),
            Target::Transaction(handle) => handle.try_lock().is_ok_and(|state| state.is_none()),
        }
    }
}

impl PostgresHandle {
    fn finish<'py>(&self, py: Python<'py>, commit: bool) -> PyResult<Bound<'py, PyAny>> {
        let target = self.target.clone();
        future_into_py(py, async move {
            let Target::Transaction(handle) = target else {
                return Err(to_pyerr(
                    "only a transaction can be committed or rolled back",
                ));
            };
            let state = handle
                .try_lock()
                .map_err(|_| busy())?
                .take()
                .ok_or_else(closed)?;
            // Once finishing starts, cancellation must not release the connection
            // before COMMIT/ROLLBACK completes. The task retains its lease.
            tokio::spawn(async move {
                let TransactionState { tx, connection } = state;
                let result = if commit {
                    tx.commit().await
                } else {
                    tx.rollback().await
                };
                drop(connection);
                result.map_err(pg_to_pyerr)
            })
            .await
            .map_err(to_pyerr)?
        })
    }
}

// These owners intentionally live as long as the cursor, even if Python drops
// the original handle. Declaring cursor first drops it before releasing a lease.
#[allow(dead_code)]
enum CursorOwner {
    Pool(Connection),
    Connection(ConnectionLease),
    Transaction(TransactionLease),
}

struct QueryState {
    cursor: Cursor,
    _owner: CursorOwner,
    /// An error `next_batch` found after the rows it returned, raised by the
    /// next call so those rows are not lost.
    pending: Option<PyErr>,
    /// `next_batch` read to the end of the rows. The next call finishes the
    /// cursor, once the rows it returned have been taken, so the connection
    /// stays busy until then, as when the rows are read one at a time.
    ended: bool,
}

impl QueryState {
    fn new(cursor: Cursor, owner: CursorOwner) -> Self {
        Self {
            cursor,
            _owner: owner,
            pending: None,
            ended: false,
        }
    }
}

/// How many rows one `next_batch` returns when not told.
const DEFAULT_BATCH: usize = 1024;

/// A streaming query result that retains its connection or transaction.
///
/// Exhaust or close the cursor to release the borrowed handle. Destroying the
/// cursor also releases the handle once any in-flight operation finishes.
#[pyclass]
pub struct PostgresCursor {
    state: Arc<Mutex<Option<QueryState>>>,
}

#[pymethods]
impl PostgresCursor {
    /// Fetch the next row asynchronously.
    ///
    /// Requires that no other read is active.
    ///
    /// Returns:
    ///     An awaitable that produces a dictionary of column names to decoded Python
    ///     values, or None when the cursor is exhausted or closed. Exhaustion releases
    ///     the borrowed connection or transaction.
    ///
    /// Raises:
    ///     DatabaseError: The database fails the query, or the connection is lost.
    ///     EncoreError: Decoding a row fails, or another read is active.
    #[pyo3(signature = () -> "typing.Awaitable[typing.Optional[dict[str, typing.Any]]]")]
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let state = self.state.clone();
        future_into_py(py, async move {
            let mut guard = state.try_lock().map_err(|_| busy())?;
            let Some(query) = guard.as_mut() else {
                return Ok(None);
            };
            match query.cursor.next().await {
                Some(Ok(row)) => match row.values() {
                    Ok(values) => Ok(Some(QueryRow(values))),
                    Err(err) => {
                        guard.take();
                        Err(to_pyerr(err))
                    }
                },
                Some(Err(err)) => {
                    guard.take();
                    Err(pg_to_pyerr(err.into()))
                }
                None => {
                    guard.take();
                    Ok(None)
                }
            }
        })
    }

    /// Fetch the next rows asynchronously.
    ///
    /// Waits for the first row and takes the ones that have already arrived
    /// after it, up to max, so a row costs no round trip of its own and a large
    /// result still streams. Requires that no other read is active.
    ///
    /// Args:
    ///     max: The most rows to fetch. Defaults to 1024.
    ///
    /// Returns:
    ///     An awaitable that produces a list of dictionaries of column names to
    ///     decoded Python values, or None when the cursor is exhausted or closed.
    ///     Exhaustion releases the borrowed connection or transaction.
    ///
    /// Raises:
    ///     DatabaseError: The database fails the query, or the connection is
    ///         lost. Raised after any rows read before the failure.
    ///     EncoreError: Decoding a row fails, or another read is active.
    #[pyo3(signature = (max = None) -> "typing.Awaitable[typing.Optional[list[dict[str, typing.Any]]]]")]
    fn next_batch<'py>(&self, py: Python<'py>, max: Option<usize>) -> PyResult<Bound<'py, PyAny>> {
        let state = self.state.clone();
        let max = max.unwrap_or(DEFAULT_BATCH).max(1);
        future_into_py(py, async move {
            let mut guard = state.try_lock().map_err(|_| busy())?;
            let Some(query) = guard.as_mut() else {
                return Ok(None);
            };
            if let Some(err) = query.pending.take() {
                guard.take();
                return Err(err);
            }
            if query.ended {
                guard.take();
                return Ok(None);
            }
            let first = match query.cursor.next().await {
                Some(Ok(row)) => row,
                Some(Err(err)) => {
                    guard.take();
                    return Err(pg_to_pyerr(err.into()));
                }
                None => {
                    guard.take();
                    return Ok(None);
                }
            };
            let mut batch = Vec::new();
            let mut next = Some(first);
            while let Some(row) = next.take() {
                match row.values() {
                    Ok(values) => batch.push(values),
                    Err(err) => {
                        // Rows before this one are returned first.
                        if batch.is_empty() {
                            guard.take();
                            return Err(to_pyerr(err));
                        }
                        query.pending = Some(to_pyerr(err));
                        break;
                    }
                }
                if batch.len() >= max {
                    break;
                }
                // The rows already received. Dropping a pending `next` loses
                // nothing: the row stream only yields a row once it is ready.
                match query.cursor.next().now_or_never() {
                    Some(Some(Ok(row))) => next = Some(row),
                    Some(Some(Err(err))) => {
                        query.pending = Some(pg_to_pyerr(err.into()));
                    }
                    Some(None) => query.ended = true,
                    None => {}
                }
            }
            Ok(Some(QueryBatch(batch)))
        })
    }

    /// Release the cursor's connection or transaction borrow.
    ///
    /// Returns:
    ///     An awaitable that completes after any active read finishes and the cursor
    ///     closes. Repeated closes have no effect.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let state = self.state.clone();
        future_into_py(py, async move {
            state.lock().await.take();
            Ok(())
        })
    }
}

fn parse_isolation(isolation: &str) -> PyResult<IsolationLevel> {
    match isolation {
        "read_committed" => Ok(IsolationLevel::ReadCommitted),
        "repeatable_read" => Ok(IsolationLevel::RepeatableRead),
        "serializable" => Ok(IsolationLevel::Serializable),
        other => Err(PyValueError::new_err(format!(
            "unknown isolation level {other:?}: expected \"read_committed\", \
             \"repeatable_read\" or \"serializable\""
        ))),
    }
}

/// Refuses a read-write transaction on a read handle, whose are read-only.
fn check_read_only(options: &TransactionOptions, read_only: bool) -> PyResult<()> {
    if read_only && options.read_only == Some(false) {
        return Err(PyTypeError::new_err(
            "read_only=False is not allowed on a read handle: transactions on a read handle are always read-only",
        ));
    }
    Ok(())
}

fn closed() -> PyErr {
    to_pyerr("database handle is closed")
}
fn busy() -> PyErr {
    to_pyerr("database handle is busy: close its active cursor or finish its transaction first")
}

fn to_row_values(params: &[Bound<'_, PyAny>]) -> PyResult<Vec<RowValue>> {
    params.iter().map(py_to_rowvalue).collect()
}

struct QueryRow(HashMap<String, RowValue>);

/// A list of rows, each a dictionary of column names to values.
struct QueryBatch(Vec<HashMap<String, RowValue>>);

impl<'py> IntoPyObject<'py> for QueryBatch {
    type Target = PyList;
    type Output = Bound<'py, PyList>;
    type Error = PyErr;

    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        let list = PyList::empty(py);
        for row in self.0 {
            list.append(QueryRow(row).into_pyobject(py)?)?;
        }
        Ok(list)
    }
}

impl<'py> IntoPyObject<'py> for QueryRow {
    type Target = PyAny;
    type Output = Bound<'py, PyAny>;
    type Error = PyErr;

    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        let dict = PyDict::new(py);
        for (key, value) in self.0 {
            dict.set_item(key, rowvalue_to_py(py, &value)?)?;
        }
        Ok(dict.into_any())
    }
}
