use crate::pvalue::{parse_pvalue, pvalue_to_js};
use crate::telemetry::parent_context;
use encore_sdk_core::api::PValue;
use encore_sdk_core::postgres;
use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt as _;
use futures::FutureExt as _;
use mappable_rc::Marc;
use napi::bindgen_prelude::{BigInt, Buffer, ToNapiValue};
use napi::{Env, JsUnknown};
use napi::{NapiRaw, sys};
use napi_derive::napi;
use std::collections::HashMap;
use std::fmt::Display;
use std::sync::{Arc, OnceLock};
use tokio::sync::{Mutex, OwnedMutexGuard};

/// A handle to a database for one access level: see [`SQLDatabase::with_access`].
#[napi]
pub struct SQLDatabase {
    db: Arc<dyn postgres::Database>,
    /// The pool the database made, shared by the handles made from this one.
    shared: Arc<OnceLock<Marc<napi::Result<postgres::Pool>>>>,
    /// What the handle may do.
    access: postgres::Access,
    /// The shared pool's view for `access`, made when the handle first needs it.
    pool: OnceLock<napi::Result<postgres::Pool>>,
}

/// What a database handle may do, which decides the connections its statements
/// run on. See [`postgres::Access`].
#[napi]
pub enum SQLAccess {
    /// Read and write, on the primary: a write or admin handle.
    ReadWrite,
    /// Read only, from a read replica if the database has a read-only pool on one.
    Read,
    /// Read only, from the primary.
    ReadPrimary,
}

impl From<SQLAccess> for postgres::Access {
    fn from(access: SQLAccess) -> Self {
        match access {
            SQLAccess::ReadWrite => Self::ReadWrite,
            SQLAccess::Read => Self::Read,
            SQLAccess::ReadPrimary => Self::ReadPrimary,
        }
    }
}

/// The isolation level of a transaction. See [`postgres::IsolationLevel`].
#[napi]
pub enum SQLIsolationLevel {
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl From<SQLIsolationLevel> for postgres::IsolationLevel {
    fn from(level: SQLIsolationLevel) -> Self {
        match level {
            SQLIsolationLevel::ReadCommitted => Self::ReadCommitted,
            SQLIsolationLevel::RepeatableRead => Self::RepeatableRead,
            SQLIsolationLevel::Serializable => Self::Serializable,
        }
    }
}

/// How a transaction runs; what isn't set is the database's default. See
/// [`postgres::TransactionOptions`].
#[napi(object)]
pub struct SQLTransactionOptions {
    pub isolation: Option<SQLIsolationLevel>,
    pub read_only: Option<bool>,
    pub deferrable: Option<bool>,
}

/// `options` for a transaction on a pool or connection that is read-only if
/// `read_only`, which refuses to make it read-write rather than ignore that.
fn transaction_options(
    options: Option<SQLTransactionOptions>,
    read_only: bool,
) -> napi::Result<postgres::TransactionOptions> {
    let Some(options) = options else {
        return Ok(postgres::TransactionOptions::default());
    };
    if read_only && options.read_only == Some(false) {
        return Err(napi::Error::new(
            napi::Status::InvalidArg,
            "read-only database handles cannot start read-write transactions (readOnly cannot be false)",
        ));
    }
    Ok(postgres::TransactionOptions {
        isolation: options.isolation.map(Into::into),
        read_only: options.read_only,
        deferrable: options.deferrable,
    })
}

#[napi]
pub struct QueryArgs {
    values: std::sync::Mutex<Vec<postgres::RowValue>>,
}

#[napi]
impl QueryArgs {
    #[napi(constructor)]
    pub fn new(params: Vec<JsUnknown>) -> napi::Result<Self> {
        let values = convert_row_values(params)?;
        Ok(Self {
            values: std::sync::Mutex::new(values),
        })
    }
}

fn convert_row_values(params: Vec<JsUnknown>) -> napi::Result<Vec<postgres::RowValue>> {
    params
        .into_iter()
        .map(|val| js_to_rowvalue(val, 0))
        .collect()
}

/// How deeply arrays may nest in a parameter, as for `parse_pvalue`'s values:
/// an array holding itself would otherwise overflow the stack.
const MAX_ARRAY_DEPTH: usize = 128;

/// Converts a query parameter. A Buffer is bytes and an `Interval` an
/// interval; an array is an array of its elements' values, and stays a
/// JSON-shaped one when they all are, so it binds to a JSON column too.
/// Anything else is a JSON-shaped value (see [`parse_pvalue`]).
fn js_to_rowvalue(val: JsUnknown, depth: usize) -> napi::Result<postgres::RowValue> {
    use napi::bindgen_prelude::{Buffer, FromNapiValue};
    use napi::{JsObject, ValueType};
    if val.is_buffer()? {
        // `Buffer`, not `JsBuffer`: an empty Buffer's data pointer may be
        // null, which `JsBuffer::into_value` builds a `Vec` from.
        let buf = Buffer::from_unknown(val)?;
        return Ok(postgres::RowValue::Bytes(buf.to_vec()));
    }
    if val.get_type()? == ValueType::Object {
        if val.is_array()? {
            if depth >= MAX_ARRAY_DEPTH {
                return Err(napi::Error::new(
                    napi::Status::InvalidArg,
                    format!(
                        "array exceeds maximum nesting depth of {MAX_ARRAY_DEPTH} (possible circular reference)"
                    ),
                ));
            }
            // Safety: checked to be an array, which is an object.
            let arr: JsObject = unsafe { val.cast() };
            let items = (0..arr.get_array_length()?)
                .map(|i| js_to_rowvalue(arr.get_element::<JsUnknown>(i)?, depth + 1))
                .collect::<napi::Result<Vec<_>>>()?;
            if items
                .iter()
                .all(|item| matches!(item, postgres::RowValue::PVal(_)))
            {
                let items = items.into_iter().map(|item| match item {
                    postgres::RowValue::PVal(val) => val,
                    _ => unreachable!("checked above"),
                });
                return Ok(postgres::RowValue::PVal(PValue::Array(items.collect())));
            }
            return Ok(postgres::RowValue::Array(items));
        }
        // Safety: checked to be an object.
        let obj: JsObject = unsafe { val.cast() };
        // An `Interval` holds its marker on its prototype; an object of JSON
        // data (parsed, or written as a literal) holds its keys as its own,
        // and stays JSON whatever they are named.
        if obj.has_property("__encore_interval")? && !obj.has_own_property("__encore_interval")? {
            return interval_from_js(&obj);
        }
    }
    Ok(postgres::RowValue::PVal(parse_pvalue(val)?))
}

/// An `Interval` parameter: its months and days within an `int4`, its
/// microseconds an integer a JS number holds exactly.
fn interval_from_js(obj: &napi::JsObject) -> napi::Result<postgres::RowValue> {
    let field = |name: &str, max: f64| -> napi::Result<f64> {
        let val = obj
            .get_named_property::<napi::JsNumber>(name)?
            .get_double()?;
        if val.fract() != 0.0 || val.abs() > max {
            return Err(napi::Error::new(
                napi::Status::InvalidArg,
                format!(
                    "Interval.{name} must be an integer with absolute value at most {max}, got {val}"
                ),
            ));
        }
        Ok(val)
    };
    Ok(postgres::RowValue::Interval {
        months: field("months", i32::MAX as f64)? as i32,
        days: field("days", i32::MAX as f64)? as i32,
        micros: field("microseconds", MAX_SAFE_INTEGER as f64)? as i64,
    })
}

/// `Number.MAX_SAFE_INTEGER`: the largest integer a JS number holds exactly,
/// along with every integer below it.
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

#[napi]
impl SQLDatabase {
    /// The database's read-write handle.
    pub(crate) fn new(db: Arc<dyn postgres::Database>) -> Self {
        Self {
            db,
            shared: Arc::new(OnceLock::new()),
            access: postgres::Access::ReadWrite,
            pool: OnceLock::new(),
        }
    }

    /// The read-write handle of a database whose pool is made already: a
    /// test's instance of it.
    pub(crate) fn with_pool(db: Arc<dyn postgres::Database>, pool: postgres::Pool) -> Self {
        Self {
            db,
            shared: Arc::new(OnceLock::from(Marc::new(Ok(pool)))),
            access: postgres::Access::ReadWrite,
            pool: OnceLock::new(),
        }
    }

    /// A handle to the database for `access`, sharing this one's pool. A read
    /// handle runs on read-only connections: a statement that writes fails
    /// with SQLSTATE 25006, and the transactions it begins are read-only. See
    /// [`postgres::Pool::with_access`].
    #[napi]
    pub fn with_access(&self, access: SQLAccess) -> SQLDatabase {
        Self {
            db: self.db.clone(),
            shared: self.shared.clone(),
            access: access.into(),
            pool: OnceLock::new(),
        }
    }

    /// Reports the connection string to connect to this database with the
    /// handle's access. A read handle's connects as its statements run, its
    /// session read-only: see [`postgres::Database::proxy_conn_string`].
    #[napi]
    pub fn conn_string(&self) -> String {
        self.db.proxy_conn_string(self.access)
    }

    /// Whether the handle runs on read-only connections, as a read handle
    /// does: its transactions are read-only whatever their options say.
    #[napi]
    pub fn is_read_only(&self) -> bool {
        self.access != postgres::Access::ReadWrite
    }

    /// Begins a transaction, with `options` if given.
    #[napi]
    pub async fn begin(
        &self,
        options: Option<SQLTransactionOptions>,
        source: Option<Buffer>,
    ) -> napi::Result<Transaction> {
        let pool = self.pool()?;
        let options = transaction_options(options, pool.is_read_only())?;
        let tx = pool
            .begin_with_options(&options)
            .with_context(parent_context(source))
            .await
            .map_err(db_err)?;

        Ok(Transaction::new(TransactionState {
            tx,
            _connection: None,
        }))
    }

    #[napi]
    pub async fn query(
        &self,
        query: String,
        args: &QueryArgs,
        source: Option<Buffer>,
    ) -> napi::Result<Cursor> {
        let values: Vec<_> = args.values.lock().unwrap().drain(..).collect();
        // The connection is taken in the query's context too: in a test
        // session the context says whose database it is one of.
        let cx = parent_context(source);
        let conn = self
            .pool()?
            .acquire()
            .with_context(cx.clone())
            .await
            .map_err(client_err)?;
        let stream = conn
            .query_raw(&query, values)
            .with_context(cx)
            .await
            .map_err(db_err)?;
        Ok(Cursor::new(stream, CursorOwner::Pool(conn)))
    }

    /// The pool the handle's statements run on, for its access.
    fn pool(&self) -> napi::Result<&postgres::Pool> {
        let pool = self.pool.get_or_init(|| match self.shared_marc().as_ref() {
            Ok(pool) => pool.with_access(self.access).map_err(db_err),
            Err(e) => Err(e.clone()),
        });
        match pool {
            Ok(pool) => Ok(pool),
            Err(e) => Err(e.clone()),
        }
    }

    fn shared_marc(&self) -> &Marc<napi::Result<postgres::Pool>> {
        self.shared.get_or_init(|| {
            let pool = self
                .db
                .pool()
                .map_err(|e| napi::Error::new(napi::Status::GenericFailure, e));
            Marc::new(pool)
        })
    }
}

type ConnectionLease = OwnedMutexGuard<Option<postgres::Connection>>;
type TransactionLease = OwnedMutexGuard<Option<TransactionState>>;

struct TransactionState {
    tx: postgres::Transaction,
    // Retain exclusive use until COMMIT/ROLLBACK completes (or drop queues rollback).
    _connection: Option<ConnectionLease>,
}

#[napi]
pub struct Transaction {
    tx: Arc<Mutex<Option<TransactionState>>>,
}

#[napi]
impl Transaction {
    #[napi]
    pub fn is_closed(&self) -> bool {
        self.tx.try_lock().is_ok_and(|state| state.is_none())
    }

    #[napi]
    pub async fn commit(&self) -> napi::Result<()> {
        self.finish(true).await
    }

    #[napi]
    pub async fn rollback(&self) -> napi::Result<()> {
        self.finish(false).await
    }

    // Transaction queries inherit the transaction's own trace context.
    #[napi]
    pub async fn query(
        &self,
        query: String,
        args: &QueryArgs,
        source: Option<Buffer>,
    ) -> napi::Result<Cursor> {
        let _ = source;
        let values: Vec<_> = args.values.lock().unwrap().drain(..).collect();
        let lease = self.tx.clone().try_lock_owned().map_err(|_| busy())?;
        let state = lease.as_ref().ok_or_else(closed)?;
        let stream = state.tx.query_raw(&query, values).await.map_err(db_err)?;
        Ok(Cursor::new(stream, CursorOwner::Transaction(lease)))
    }
}

impl Transaction {
    fn new(state: TransactionState) -> Self {
        Self {
            tx: Arc::new(Mutex::new(Some(state))),
        }
    }

    async fn finish(&self, commit: bool) -> napi::Result<()> {
        let state = self
            .tx
            .try_lock()
            .map_err(|_| busy())?
            .take()
            .ok_or_else(closed)?;
        tokio::spawn(async move {
            let TransactionState { tx, _connection } = state;
            let result = if commit {
                tx.commit().await
            } else {
                tx.rollback().await
            };
            drop(_connection);
            result.map_err(db_err)
        })
        .await
        .map_err(to_napi_err)?
    }
}

#[allow(dead_code)]
enum CursorOwner {
    Pool(postgres::Connection),
    Connection(ConnectionLease),
    Transaction(TransactionLease),
}

struct CursorState {
    stream: Option<postgres::Cursor>,
    owner: Option<CursorOwner>,
    rows_affected: Option<u64>,
    /// An error `next_batch` read after the rows it returned, reported by the
    /// next call so those rows are not lost.
    pending_err: Option<postgres::Error>,
    /// `next_batch` read to the end of the rows. The stream is finished by the
    /// next call, once the rows it returned have been taken, so the connection
    /// stays busy until then, as when the rows were read one at a time.
    ended: bool,
}

impl CursorState {
    /// Ends the stream: records the rows affected and releases the
    /// connection.
    fn finish(&mut self) {
        if let Some(stream) = self.stream.take() {
            self.rows_affected = stream.rows_affected();
        }
        self.owner.take();
    }
}

#[napi]
pub struct Cursor {
    state: Mutex<CursorState>,
}

impl Cursor {
    fn new(stream: postgres::Cursor, owner: CursorOwner) -> Self {
        Self {
            state: Mutex::new(CursorState {
                stream: Some(stream),
                owner: Some(owner),
                rows_affected: None,
                pending_err: None,
                ended: false,
            }),
        }
    }
}

#[napi]
pub struct Row {
    row: postgres::Row,
}

#[napi]
impl Row {
    /// The row's values by column name. An `int8` is a number, or a `bigint`
    /// outside the integers a JS number holds exactly, so it is never rounded.
    #[napi]
    pub fn values(&self, env: Env) -> napi::Result<HashMap<String, JsUnknown>> {
        let vals = self.row.values()?;
        let mut map = HashMap::with_capacity(vals.len());
        for (key, val) in vals {
            let val = rowvalue_to_js(env, val)?;
            map.insert(key, val);
        }
        Ok(map)
    }
}

/// Converts one decoded column value to JS. Recursive so array elements keep
/// their own representation — a `bytea[]` column becomes a JS array of
/// ArrayBuffers rather than of strings.
fn rowvalue_to_js(env: Env, val: postgres::RowValue) -> napi::Result<JsUnknown> {
    Ok(match val {
        postgres::RowValue::PVal(val) => pvalue_to_js(env, &val)?,
        // An ISO 8601 string, as Postgres writes it: exact, and what
        // `Temporal.Duration.from` reads (but for mixed signs, `P1M-2D`).
        postgres::RowValue::Interval {
            months,
            days,
            micros,
        } => env
            .create_string(&postgres::interval_iso8601(months, days, micros))?
            .into_unknown(),
        postgres::RowValue::Bytes(val) => env.create_arraybuffer_with_data(val)?.into_unknown(),
        postgres::RowValue::Uuid(val) => env.create_string(&val.to_string())?.into_unknown(),
        postgres::RowValue::Cidr(val) => env.create_string(&val.to_string())?.into_unknown(),
        postgres::RowValue::Inet(val) => env.create_string(&val.to_string())?.into_unknown(),
        // As before these had their own variants: a timestamp is a Date at
        // that wall-clock time in UTC, dates and times are strings.
        postgres::RowValue::Timestamp(val) => env
            .create_date(val.and_utc().timestamp_millis() as f64)?
            .into_unknown(),
        postgres::RowValue::Date(val) => env.create_string(&val.to_string())?.into_unknown(),
        postgres::RowValue::Time(val) => env.create_string(&val.to_string())?.into_unknown(),
        postgres::RowValue::Array(vals) => {
            let mut out = env.create_array(vals.len() as u32)?;
            for (i, v) in vals.into_iter().enumerate() {
                out.set(i as u32, rowvalue_to_js(env, v)?)?;
            }
            out.coerce_to_object()?.into_unknown()
        }
    })
}

/// How many rows one `nextBatch` returns when not told.
const DEFAULT_BATCH: u32 = 1024;

/// Rows as JS objects keyed by column name, made on the JS thread when
/// `nextBatch` resolves, so a row costs no round trip of its own.
pub struct RowBatch(Vec<postgres::Row>);

impl ToNapiValue for RowBatch {
    unsafe fn to_napi_value(raw: sys::napi_env, batch: Self) -> napi::Result<sys::napi_value> {
        // SAFETY: napi calls this on the JS thread with its live env.
        let env = unsafe { Env::from_raw(raw) };
        let mut out = env.create_array_with_length(batch.0.len())?;
        for (i, row) in batch.0.into_iter().enumerate() {
            let mut obj = env.create_object()?;
            for (key, val) in row.values()? {
                obj.set_named_property(&key, rowvalue_to_js(env, val)?)?;
            }
            out.set_element(i as u32, obj)?;
        }
        Ok(unsafe { out.raw() })
    }
}

#[napi]
impl Cursor {
    /// The next rows, as objects keyed by column name: at least one, and as
    /// many more as have already arrived, up to `max`; null once there are
    /// none. Waits only for the first, so a large result still streams.
    #[napi(ts_return_type = "Promise<Array<Record<string, any>> | null>")]
    pub async fn next_batch(&self, max: Option<u32>) -> napi::Result<Option<RowBatch>> {
        let max = max.unwrap_or(DEFAULT_BATCH).max(1) as usize;
        let mut state = self.state.lock().await;
        if let Some(err) = state.pending_err.take() {
            state.finish();
            return Err(client_err(err));
        }
        if state.ended {
            state.finish();
            return Ok(None);
        }
        let Some(stream) = state.stream.as_mut() else {
            return Ok(None);
        };
        let first = match stream.next().await {
            Some(Ok(row)) => row,
            Some(Err(err)) => {
                state.finish();
                return Err(client_err(err));
            }
            None => {
                state.finish();
                return Ok(None);
            }
        };
        let mut rows = vec![first];
        // The rows already received. Dropping a pending `next` loses
        // nothing: the row stream only yields a row once it is ready.
        while rows.len() < max {
            match stream.next().now_or_never() {
                Some(Some(Ok(row))) => rows.push(row),
                Some(Some(Err(err))) => {
                    state.pending_err = Some(err.into());
                    break;
                }
                Some(None) => {
                    state.ended = true;
                    break;
                }
                None => break,
            }
        }
        Ok(Some(RowBatch(rows)))
    }

    #[napi]
    pub async fn next(&self) -> napi::Result<Option<Row>> {
        let mut state = self.state.lock().await;
        let Some(stream) = state.stream.as_mut() else {
            return Ok(None);
        };
        match stream.next().await {
            Some(Ok(row)) => Ok(Some(Row { row })),
            result => {
                state.rows_affected = stream.rows_affected();
                state.stream.take();
                state.owner.take();
                match result {
                    Some(Err(err)) => Err(client_err(err)),
                    _ => Ok(None),
                }
            }
        }
    }

    #[napi]
    pub async fn rows_affected(&self) -> napi::Result<BigInt> {
        self.state
            .lock()
            .await
            .rows_affected
            .map(BigInt::from)
            .ok_or_else(|| to_napi_err("query has not completed"))
    }

    #[napi]
    pub async fn close(&self) {
        let mut state = self.state.lock().await;
        state.stream.take();
        state.owner.take();
    }
}

#[napi]
impl SQLDatabase {
    /// Takes a connection out of the pool, in the context `source` names:
    /// the host's active span context, as a query is given it.
    #[napi]
    pub async fn acquire(&self, source: Option<Buffer>) -> napi::Result<SQLConn> {
        let conn = self
            .pool()?
            .acquire()
            .with_context(parent_context(source))
            .await
            .map_err(client_err)?;
        Ok(SQLConn {
            read_only: conn.is_read_only(),
            inner: Arc::new(Mutex::new(Some(conn))),
        })
    }
}

#[napi]
pub struct SQLConn {
    inner: Arc<Mutex<Option<postgres::Connection>>>,
    /// Whether it was acquired from a read handle: see
    /// [`postgres::Connection::is_read_only`].
    read_only: bool,
}

#[napi]
impl SQLConn {
    #[napi]
    pub async fn close(&self) -> napi::Result<()> {
        let conn = self.inner.try_lock().map_err(|_| busy())?.take();
        if let Some(conn) = conn {
            conn.close().await;
        }
        Ok(())
    }

    /// Whether the connection was acquired from a read handle: its
    /// transactions are read-only whatever their options say.
    #[napi]
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    #[napi]
    pub async fn begin(
        &self,
        options: Option<SQLTransactionOptions>,
        source: Option<Buffer>,
    ) -> napi::Result<Transaction> {
        let options = transaction_options(options, self.read_only)?;
        let lease = self.inner.clone().try_lock_owned().map_err(|_| busy())?;
        let tx = lease
            .as_ref()
            .ok_or_else(closed)?
            .begin_with_options(&options)
            .with_context(parent_context(source))
            .await
            .map_err(db_err)?;
        Ok(Transaction::new(TransactionState {
            tx,
            _connection: Some(lease),
        }))
    }

    #[napi]
    pub async fn query(
        &self,
        query: String,
        args: &QueryArgs,
        source: Option<Buffer>,
    ) -> napi::Result<Cursor> {
        let values: Vec<_> = args.values.lock().unwrap().drain(..).collect();
        let lease = self.inner.clone().try_lock_owned().map_err(|_| busy())?;
        let stream = lease
            .as_ref()
            .ok_or_else(closed)?
            .query_raw(&query, values)
            .with_context(parent_context(source))
            .await
            .map_err(db_err)?;
        Ok(Cursor::new(stream, CursorOwner::Connection(lease)))
    }
}

fn busy() -> napi::Error {
    to_napi_err("database handle has an active operation, cursor, or transaction")
}

fn closed() -> napi::Error {
    to_napi_err("database handle is closed")
}

fn to_napi_err<E: Display>(e: E) -> napi::Error {
    napi::Error::new(napi::Status::GenericFailure, e.to_string())
}

/// Begins the reason of an error that is a [`postgres::DatabaseError`], which
/// the rest of the reason holds as JSON. The SDK's `storage/postgres` throws
/// such an error as a `DatabaseError` (see `errors.ts`, which has the same
/// prefix).
const DATABASE_ERROR_PREFIX: &str = "encore:postgres.DatabaseError:";

/// `err` as a JS error: a `DatabaseError` if the server reported it or the
/// database could not be reached, and otherwise, as for the caller's
/// mistakes, a plain one.
fn db_err(err: postgres::Error) -> napi::Error {
    match err.database_error() {
        Some(db) => database_error(&db),
        None => to_napi_err(err),
    }
}

/// [`db_err`] for the calls that fail with the client's own error, such as
/// [`postgres::Pool::acquire`].
fn client_err<E>(err: E) -> napi::Error
where
    postgres::Error: From<E>,
{
    db_err(err.into())
}

/// The JS error for `err`: see [`DATABASE_ERROR_PREFIX`]. Its `message` is
/// the error as it displays.
fn database_error(err: &postgres::DatabaseError) -> napi::Error {
    let json = serde_json::json!({
        "message": err.to_string(),
        "code": err.code.as_str(),
        "sqlState": err.sql_state,
        "severity": err.severity,
        "detail": err.details.detail,
        "hint": err.details.hint,
        "schemaName": err.details.schema_name,
        "tableName": err.details.table_name,
        "columnName": err.details.column_name,
        "dataTypeName": err.details.data_type_name,
        "constraintName": err.details.constraint_name,
    });
    napi::Error::new(
        napi::Status::GenericFailure,
        format!("{DATABASE_ERROR_PREFIX}{json}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn database_error_reason_is_prefixed_json() {
        let mut err = postgres::DatabaseError::connection_failure("connection refused");
        err.details.detail = Some("Key (id)=(1) already exists.".into());
        let reason = database_error(&err).reason;
        let json = reason
            .strip_prefix(DATABASE_ERROR_PREFIX)
            .expect("the prefix");
        let got: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(
            got,
            serde_json::json!({
                "message": "ERROR: connection refused (Code connection_failure: SQLSTATE 08001)",
                "code": "connection_failure",
                "sqlState": "08001",
                "severity": "ERROR",
                "detail": "Key (id)=(1) already exists.",
                "hint": null,
                "schemaName": null,
                "tableName": null,
                "columnName": null,
                "dataTypeName": null,
                "constraintName": null,
            })
        );
    }

    #[test]
    fn read_only_transactions_refuse_read_write() {
        let opts = |read_only| SQLTransactionOptions {
            isolation: Some(SQLIsolationLevel::Serializable),
            read_only,
            deferrable: None,
        };
        assert!(transaction_options(Some(opts(Some(false))), true).is_err());
        for read_only in [None, Some(true)] {
            assert!(transaction_options(Some(opts(read_only)), true).is_ok());
        }
        assert_eq!(
            transaction_options(Some(opts(Some(false))), false)
                .unwrap()
                .begin_statement(),
            "BEGIN ISOLATION LEVEL SERIALIZABLE READ WRITE"
        );
        assert_eq!(
            transaction_options(None, true).unwrap(),
            postgres::TransactionOptions::default()
        );
    }

    #[test]
    fn closed_connections_are_database_errors() {
        let err = db_err(postgres::Error::Closed);
        assert!(
            err.reason.starts_with(DATABASE_ERROR_PREFIX),
            "{}",
            err.reason
        );
    }
}
