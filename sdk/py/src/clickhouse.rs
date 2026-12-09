//! Native ClickHouse handles and streaming cursors for the Python SDK.
//!
//! A handle is a database and an access level: every call is one request
//! over ClickHouse's HTTP interface, as the user of that level. There are no
//! connections or transactions to hold. A cursor streams a query's rows and
//! hands them to Python in batches, which keeps the cost of crossing into
//! Python per batch rather than per row.
//!
//! Rows map ClickHouse types to Python's as the design has it: integers to
//! `int`, floats to `float`, decimals to `decimal.Decimal`, strings to `str`
//! (or `bytes` when not UTF-8), `UUID` to `uuid.UUID`, dates to
//! `datetime.date`, timestamps to aware `datetime.datetime`s in the column's
//! zone (UTC when it has none), `Time`/`Time64` to `datetime.timedelta`, IPs
//! to `ipaddress` addresses, arrays to lists, tuples to tuples, maps to
//! dicts, and `JSON` to what `json.loads` makes of it.
//!
//! Parameters take the same types and `bool`, `bytes` and `None`; an `int`
//! is an `Int64`, or wider when it doesn't fit. `encore.storage.clickhouse.Typed`
//! says what type to make of a value where its Python type alone doesn't.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use chrono::{DateTime, NaiveDateTime, Utc};
use encore_sdk_core::EncoreName;
use encore_sdk_core::clickhouse::{
    Access, Column, Database, Insert, InsertRows, Query, Rows, Summary, Type, Value,
};
use encore_sdk_core::test_scope::TestScope;
use pyo3::IntoPyObjectExt;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyDate, PyDateTime, PyDelta, PyDict, PyFloat, PyInt, PyList,
    PyMapping, PyMemoryView, PyString, PyTuple, PyType, PyTzInfoAccess,
};
use tokio::sync::{Mutex, OnceCell};

use crate::aio::future_into_py;
use crate::error::{ch_decode, ch_invalid, ch_to_pyerr, to_pyerr};
use crate::telemetry::parent_context;
use crate::test_scope::scope_err;

/// What a handle may do: which of the database's users its requests are
/// made as. A level without a user of its own uses the next one up, and
/// reads made so are kept read-only by setting.
#[pyclass(eq, eq_int, from_py_object)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClickHouseAccess {
    Read,
    Write,
    Admin,
}

impl From<ClickHouseAccess> for Access {
    fn from(access: ClickHouseAccess) -> Self {
        match access {
            ClickHouseAccess::Read => Self::Read,
            ClickHouseAccess::Write => Self::Write,
            ClickHouseAccess::Admin => Self::Admin,
        }
    }
}

/// Where a handle's database comes from.
#[derive(Clone)]
enum Source {
    /// The app's database.
    Database(Arc<Database>),
    /// A test's instance of the database of this name, which its scope
    /// provisions when first asked for.
    Test(Arc<TestScope>, EncoreName),
}

impl Source {
    /// The test's instance, which provisioning waits on the daemon for.
    fn provision(scope: &TestScope, name: &EncoreName) -> PyResult<Arc<Database>> {
        let _guard = pyo3_async_runtimes::tokio::get_runtime().enter();
        scope.clickhouse(name).map_err(scope_err)
    }
}

/// A handle to a ClickHouse database at an access level.
#[pyclass(frozen)]
pub struct ClickHouseDatabase {
    source: Source,
    /// The database, once a test's is provisioned; shared by the handles
    /// made from one another.
    db: Arc<OnceCell<Arc<Database>>>,
    access: Access,
}

impl ClickHouseDatabase {
    /// The app's database, as a write handle.
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            source: Source::Database(db),
            db: Arc::new(OnceCell::new()),
            access: Access::Write,
        }
    }

    /// A test's write handle on its instance of the database `name`, which
    /// the scope provisions when the handle is first used.
    pub fn for_test(scope: Arc<TestScope>, name: EncoreName) -> Self {
        Self {
            source: Source::Test(scope, name),
            db: Arc::new(OnceCell::new()),
            access: Access::Write,
        }
    }

    fn target(&self) -> Target {
        Target {
            source: self.source.clone(),
            db: self.db.clone(),
            access: self.access,
        }
    }
}

/// What a call needs of its handle, owned by the call's future.
struct Target {
    source: Source,
    db: Arc<OnceCell<Arc<Database>>>,
    access: Access,
}

impl Target {
    async fn database(&self) -> PyResult<Arc<Database>> {
        match &self.source {
            Source::Database(db) => Ok(db.clone()),
            Source::Test(scope, name) => self
                .db
                .get_or_try_init(|| async {
                    let (scope, name) = (scope.clone(), name.clone());
                    tokio::task::spawn_blocking(move || Source::provision(&scope, &name))
                        .await
                        .map_err(to_pyerr)?
                })
                .await
                .cloned(),
        }
    }
}

#[pymethods]
impl ClickHouseDatabase {
    /// Return a handle to the same database for another access level.
    ///
    /// Args:
    ///     access: What the handle may do.
    ///
    /// Returns:
    ///     A handle whose requests are made as that level's user.
    #[pyo3(signature = (access) -> "ClickHouseDatabase")]
    fn with_access(&self, access: ClickHouseAccess) -> ClickHouseDatabase {
        ClickHouseDatabase {
            source: self.source.clone(),
            db: self.db.clone(),
            access: access.into(),
        }
    }

    /// Return a URL to connect to the database with as the handle's user.
    ///
    /// Returns:
    ///     `http[s]://user:password@host:port/database`.
    ///
    /// Raises:
    ///     DatabaseError: The database is not configured, or has no user for
    ///         the handle's access level.
    #[pyo3(signature = () -> "str")]
    fn conn_string(&self, py: Python<'_>) -> PyResult<String> {
        let access = self.access;
        py.detach(|| {
            let db = match &self.source {
                Source::Database(db) => db.clone(),
                Source::Test(scope, name) => match self.db.get() {
                    Some(db) => db.clone(),
                    None => {
                        let db = Source::provision(scope, name)?;
                        // Another call may have provisioned it meanwhile:
                        // the scope hands both the same instance.
                        let _ = self.db.set(db.clone());
                        db
                    }
                },
            };
            db.connection_string(access).map_err(ch_to_pyerr)
        })
    }

    /// Start a query and return an awaitable cursor over its rows.
    ///
    /// Args:
    ///     sql: The query, its parameters named and typed in it as
    ///         `{name:Type}`.
    ///     params: The parameters' values, by name.
    ///     settings: Settings for this query only, by name.
    ///     query_id: The query's id on the server; None lets it choose one.
    ///     source: Encoded parent tracing context, or None when no context is active.
    ///
    /// Returns:
    ///     An awaitable that produces a ClickHouseCursor once the server has
    ///     started sending rows.
    ///
    /// Raises:
    ///     DatabaseError: A parameter can't be sent, or the server can't be
    ///         reached or fails the query.
    #[pyo3(
        signature = (sql, params=None, settings=None, query_id=None, source=None)
            -> "typing.Awaitable[ClickHouseCursor]"
    )]
    fn query<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        params: Option<&Bound<'py, PyAny>>,
        settings: Option<Vec<(String, String)>>,
        query_id: Option<String>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let q = make_query(sql, params, settings, query_id)?;
        let target = self.target();
        let parent = parent_context(source);
        future_into_py(py, async move {
            let db = target.database().await?;
            let rows = db
                .query_in(target.access, q, &parent)
                .await
                .map_err(ch_to_pyerr)?;
            Ok(ClickHouseCursor {
                columns: rows.columns().clone(),
                query_id: rows.query_id().to_string(),
                rows: Arc::new(Mutex::new(Some(rows))),
            })
        })
    }

    /// Run a statement, discarding any rows it returns.
    ///
    /// Args:
    ///     sql: The statement, its parameters named and typed in it as
    ///         `{name:Type}`.
    ///     params: The parameters' values, by name.
    ///     settings: Settings for this statement only, by name.
    ///     query_id: The statement's id on the server; None lets it choose one.
    ///     source: Encoded parent tracing context, or None when no context is active.
    ///
    /// Returns:
    ///     An awaitable that produces the server's summary: (rows written,
    ///     bytes written, rows read, query id).
    ///
    /// Raises:
    ///     DatabaseError: A parameter can't be sent, or the server can't be
    ///         reached or fails the statement.
    #[pyo3(
        signature = (sql, params=None, settings=None, query_id=None, source=None)
            -> "typing.Awaitable[tuple[int, int, int, str]]"
    )]
    fn exec<'py>(
        &self,
        py: Python<'py>,
        sql: String,
        params: Option<&Bound<'py, PyAny>>,
        settings: Option<Vec<(String, String)>>,
        query_id: Option<String>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let q = make_query(sql, params, settings, query_id)?;
        let target = self.target();
        let parent = parent_context(source);
        future_into_py(py, async move {
            let db = target.database().await?;
            let summary = db
                .exec_in(target.access, q, &parent)
                .await
                .map_err(ch_to_pyerr)?;
            Ok(summary_tuple(summary))
        })
    }

    /// Insert rows into a table.
    ///
    /// The columns are the union of the rows' keys, in the order first seen.
    /// A column a row has no key for is sent as NULL, which a column that
    /// isn't Nullable takes as its default. (The core's insert can't leave
    /// a row's value out, which would give a Nullable column its DEFAULT.)
    ///
    /// Args:
    ///     table: The table, as `table` or `database.table`.
    ///     rows: The rows: mappings of column names to values.
    ///     settings: Settings for this insert only, by name.
    ///     source: Encoded parent tracing context, or None when no context is active.
    ///
    /// Returns:
    ///     An awaitable that produces the server's summary: (rows written,
    ///     bytes written, rows read, query id). No rows insert nothing, and
    ///     produce zeros.
    ///
    /// Raises:
    ///     DatabaseError: A value can't be sent, the table name is invalid, or
    ///         the server can't be reached or fails the insert.
    #[pyo3(
        signature = (table, rows, settings=None, source=None)
            -> "typing.Awaitable[tuple[int, int, int, str]]"
    )]
    fn insert<'py>(
        &self,
        py: Python<'py>,
        table: String,
        rows: &Bound<'py, PyAny>,
        settings: Option<Vec<(String, String)>>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let (columns, rows) = insert_rows(rows)?;
        let settings = settings.unwrap_or_default();
        let target = self.target();
        let parent = parent_context(source);
        future_into_py(py, async move {
            if rows.is_empty() {
                return Ok(summary_tuple(Summary::default()));
            }
            let db = target.database().await?;
            let insert = Insert {
                table,
                columns,
                rows,
                settings,
                query_id: None,
            };
            let summary = db
                .insert_in(target.access, insert, &parent)
                .await
                .map_err(ch_to_pyerr)?;
            Ok(summary_tuple(summary))
        })
    }
}

fn summary_tuple(s: Summary) -> (u64, u64, u64, String) {
    (s.written_rows, s.written_bytes, s.read_rows, s.query_id)
}

fn make_query(
    sql: String,
    params: Option<&Bound<'_, PyAny>>,
    settings: Option<Vec<(String, String)>>,
    query_id: Option<String>,
) -> PyResult<Query> {
    let mut q = Query::new(sql);
    if let Some(params) = params.filter(|p| !p.is_none()) {
        let params = params
            .cast::<PyMapping>()
            .map_err(|_| ch_invalid("query parameters must be a mapping of names to values"))?;
        for item in params.items()?.iter() {
            let (name, value): (Bound<'_, PyAny>, Bound<'_, PyAny>) = item.extract()?;
            let name: String = name
                .extract()
                .map_err(|_| ch_invalid("query parameter names must be str"))?;
            let value = py_to_value(&value)
                .map_err(|e| with_context(e, &format!("query parameter '{name}'")))?;
            q.params.push((name, value));
        }
    }
    q.settings = settings.unwrap_or_default();
    q.query_id = query_id;
    Ok(q)
}

/// An insert's columns, the union of its rows' keys in the order first
/// seen, and each row's values for them: none where it has no key, which
/// gives the column its default.
fn insert_rows(rows: &Bound<'_, PyAny>) -> PyResult<(Vec<String>, InsertRows)> {
    let mut columns: Vec<String> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<Vec<Option<Value>>> = Vec::new();
    for (n, row) in rows.try_iter()?.enumerate() {
        let row = row?;
        let mut values = vec![None; columns.len()];
        let mut set = |key: Bound<'_, PyAny>, value: Bound<'_, PyAny>| -> PyResult<()> {
            let key: String = key
                .extract()
                .map_err(|_| ch_invalid(format!("row {n} has a non-str column name")))?;
            let value = py_to_value(&value)
                .map_err(|e| with_context(e, &format!("row {n}'s column '{key}'")))?;
            let i = match index.get(&key) {
                Some(i) => *i,
                None => {
                    index.insert(key.clone(), columns.len());
                    columns.push(key);
                    values.push(None);
                    columns.len() - 1
                }
            };
            values[i] = Some(value);
            Ok(())
        };
        if let Ok(dict) = row.cast::<PyDict>() {
            for (k, v) in dict.iter() {
                set(k, v)?;
            }
        } else if let Ok(mapping) = row.cast::<PyMapping>() {
            for item in mapping.items()?.iter() {
                let (k, v) = item.extract()?;
                set(k, v)?;
            }
        } else {
            return Err(ch_invalid(format!(
                "row {n} is a {}, not a mapping of column names to values",
                type_name(&row)
            )));
        }
        out.push(values);
    }
    // Rows before a column was first seen have no value for it.
    for row in &mut out {
        row.resize(columns.len(), None);
    }
    Ok((columns, out))
}

/// A conversion error, saying which value it was about.
fn with_context(err: PyErr, what: &str) -> PyErr {
    Python::attach(|py| {
        let message = err.value(py).to_string();
        ch_invalid(format!("{what}: {message}"))
    })
}

/// A streaming query result. Its rows are read in batches; closing it, or
/// dropping it, stops a read-only query on the server.
#[pyclass(frozen)]
pub struct ClickHouseCursor {
    columns: Arc<[Column]>,
    query_id: String,
    rows: Arc<Mutex<Option<Rows>>>,
}

#[pymethods]
impl ClickHouseCursor {
    /// The result's columns: (name, ClickHouse type) pairs.
    #[getter]
    fn columns(&self) -> Vec<(String, String)> {
        self.columns
            .iter()
            .map(|c| (c.name.clone(), c.type_name.clone()))
            .collect()
    }

    /// The query's id on the server.
    #[getter]
    fn query_id(&self) -> String {
        self.query_id.clone()
    }

    /// Fetch the next rows.
    ///
    /// Args:
    ///     max: The most rows to fetch.
    ///
    /// Returns:
    ///     An awaitable that produces up to max dictionaries of column names
    ///     to values, or None once the rows are exhausted or the cursor
    ///     closed.
    ///
    /// Raises:
    ///     DatabaseError: The server fails the query while sending its rows,
    ///         or they can't be decoded.
    #[pyo3(signature = (max) -> "typing.Awaitable[typing.Optional[list[dict[str, typing.Any]]]]")]
    fn next_batch<'py>(&self, py: Python<'py>, max: usize) -> PyResult<Bound<'py, PyAny>> {
        let rows = self.rows.clone();
        let columns = self.columns.clone();
        future_into_py(py, async move {
            let mut guard = rows
                .try_lock()
                .map_err(|_| to_pyerr("cursor is busy: another read is already active"))?;
            let mut batch = Vec::new();
            while batch.len() < max.max(1) {
                let Some(stream) = guard.as_mut() else {
                    break;
                };
                match stream.next().await {
                    Ok(Some(row)) => batch.push(row),
                    Ok(None) => {
                        guard.take();
                    }
                    Err(err) => {
                        guard.take();
                        return Err(ch_to_pyerr(err));
                    }
                }
            }
            if batch.is_empty() {
                return Ok(None);
            }
            Ok(Some(Batch {
                columns,
                rows: batch,
            }))
        })
    }

    /// Close the cursor: a read-only query still running stops.
    ///
    /// Returns:
    ///     An awaitable that completes once any active read finishes.
    ///     Repeated closes have no effect.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let rows = self.rows.clone();
        future_into_py(py, async move {
            rows.lock().await.take();
            Ok(())
        })
    }
}

/// Rows on their way to Python, as a list of dicts.
struct Batch {
    columns: Arc<[Column]>,
    rows: Vec<Vec<Value>>,
}

impl<'py> IntoPyObject<'py> for Batch {
    type Target = PyList;
    type Output = Bound<'py, PyList>;
    type Error = PyErr;

    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        let names: Vec<Bound<'py, PyString>> = self
            .columns
            .iter()
            .map(|c| PyString::new(py, &c.name))
            .collect();
        let mut conv = ToPy::new(py);
        let list = PyList::empty(py);
        for row in self.rows {
            let dict = PyDict::new(py);
            for (name, value) in names.iter().zip(row) {
                dict.set_item(name, conv.value(value)?)?;
            }
            list.append(dict)?;
        }
        Ok(list)
    }
}

macro_rules! imported {
    ($fn:ident, $module:literal, $name:literal) => {
        fn $fn(py: Python<'_>) -> PyResult<&Bound<'_, PyAny>> {
            static CELL: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
            CELL.get_or_try_init(py, || {
                Ok::<_, PyErr>(py.import($module)?.getattr($name)?.unbind())
            })
            .map(|v| v.bind(py))
        }
    };
}

imported!(decimal_class, "decimal", "Decimal");
imported!(uuid_class, "uuid", "UUID");
imported!(ipv4_class, "ipaddress", "IPv4Address");
imported!(ipv6_class, "ipaddress", "IPv6Address");
imported!(json_loads, "json", "loads");
imported!(json_dumps, "json", "dumps");
imported!(zoneinfo_class, "zoneinfo", "ZoneInfo");

/// `encore.storage.clickhouse.Typed`.
fn typed_class(py: Python<'_>) -> PyResult<&Bound<'_, PyType>> {
    static TYPED: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    TYPED.import(py, "encore.storage.clickhouse", "Typed")
}

/// Converts values to Python, remembering the zones it has looked up.
struct ToPy<'py> {
    py: Python<'py>,
    /// Each zone's `ZoneInfo`, or None for one Python doesn't know.
    zones: HashMap<Arc<str>, Option<Bound<'py, PyAny>>>,
}

impl<'py> ToPy<'py> {
    fn new(py: Python<'py>) -> Self {
        Self {
            py,
            zones: HashMap::new(),
        }
    }

    fn value(&mut self, v: Value) -> PyResult<Bound<'py, PyAny>> {
        let py = self.py;
        match v {
            Value::Null => Ok(py.None().into_bound(py)),
            Value::Bool(b) => b.into_bound_py_any(py),
            Value::Int(i) => i.into_bound_py_any(py),
            Value::UInt(i) => i.into_bound_py_any(py),
            Value::Int128(i) => i.into_bound_py_any(py),
            Value::UInt128(i) => i.into_bound_py_any(py),
            Value::BigInt(s) => py.get_type::<PyInt>().call1((s,)),
            Value::Float32(f) => f64::from(f).into_bound_py_any(py),
            Value::Float64(f) => f.into_bound_py_any(py),
            Value::Decimal(s) => decimal_class(py)?.call1((s,)),
            Value::String(b) => match std::str::from_utf8(&b) {
                Ok(s) => Ok(PyString::new(py, s).into_any()),
                Err(_) => Ok(PyBytes::new(py, &b).into_any()),
            },
            Value::Enum(s) => s.into_bound_py_any(py),
            Value::Uuid(u) => {
                let kwargs = PyDict::new(py);
                kwargs.set_item("int", u.as_u128())?;
                uuid_class(py)?.call((), Some(&kwargs))
            }
            Value::Date(days) => Value::as_naive_date(days)
                .ok_or_else(|| {
                    ch_decode(format!("date {days} days from 1970-01-01 is out of range"))
                })?
                .into_bound_py_any(py),
            Value::DateTime { ref tz, .. } | Value::DateTime64 { ref tz, .. } => {
                let tz = tz.clone();
                self.timestamp(&v, tz)
            }
            Value::Time(secs) => chrono::Duration::seconds(secs).into_bound_py_any(py),
            Value::Time64 { ticks, precision } => {
                let micros = if precision <= 6 {
                    ticks.saturating_mul(10i64.pow(6 - u32::from(precision)))
                } else {
                    ticks / 10i64.pow(u32::from(precision.min(18)) - 6)
                };
                chrono::Duration::microseconds(micros).into_bound_py_any(py)
            }
            Value::Ipv4(ip) => ipv4_class(py)?.call1((u32::from(ip),)),
            Value::Ipv6(ip) => ipv6_class(py)?.call1((u128::from(ip),)),
            Value::Array(items) => {
                let list = PyList::empty(py);
                for item in items {
                    list.append(self.value(item)?)?;
                }
                Ok(list.into_any())
            }
            Value::Tuple(items) => {
                let items = items
                    .into_iter()
                    .map(|v| self.value(v))
                    .collect::<PyResult<Vec<_>>>()?;
                Ok(PyTuple::new(py, items)?.into_any())
            }
            Value::Map(entries) => {
                let dict = PyDict::new(py);
                for (k, v) in entries {
                    dict.set_item(self.value(k)?, self.value(v)?)?;
                }
                Ok(dict.into_any())
            }
            Value::Json(s) => json_loads(py)?.call1((s,)),
        }
    }

    /// A timestamp as an aware `datetime`: in its column's zone, or UTC.
    fn timestamp(&mut self, v: &Value, tz: Option<Arc<str>>) -> PyResult<Bound<'py, PyAny>> {
        let (secs, nanos) = v
            .epoch()
            .ok_or_else(|| ch_decode("timestamp is out of range"))?;
        let utc = DateTime::<Utc>::from_timestamp(secs, nanos)
            .ok_or_else(|| ch_decode("timestamp is out of range"))?
            .into_bound_py_any(self.py)?;
        let zone = match tz {
            Some(tz) if &*tz != "UTC" => self.zone(tz)?,
            _ => None,
        };
        match zone {
            Some(zone) => utc.call_method1("astimezone", (zone,)),
            None => Ok(utc),
        }
    }

    /// The `ZoneInfo` of a column's zone, or None when Python has no such
    /// zone (no time zone database, say): its timestamps are UTC then.
    fn zone(&mut self, tz: Arc<str>) -> PyResult<Option<Bound<'py, PyAny>>> {
        if let Some(zone) = self.zones.get(&tz) {
            return Ok(zone.clone());
        }
        let zone = zoneinfo_class(self.py)
            .and_then(|class| class.call1((&*tz,)))
            .ok();
        self.zones.insert(tz, zone.clone());
        Ok(zone)
    }
}

/// How deep values may nest: a self-referential container, or one nested
/// deeper than any column type, is refused rather than overflowing the stack.
const MAX_DEPTH: usize = 64;

thread_local! {
    static DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// One level of a conversion's nesting, for as long as it lives.
struct Nested;

impl Nested {
    fn enter() -> PyResult<Nested> {
        let depth = DEPTH.with(|d| {
            d.set(d.get() + 1);
            d.get()
        });
        // Made first, so that dropping it on the error path undoes the count.
        let nested = Nested;
        if depth > MAX_DEPTH {
            return Err(ch_invalid(format!(
                "value nests deeper than {MAX_DEPTH} levels (or contains a cycle)"
            )));
        }
        Ok(nested)
    }
}

impl Drop for Nested {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get() - 1));
    }
}

/// Converts a Python value into a ClickHouse value: a query parameter's, or
/// an inserted row's.
pub fn py_to_value(obj: &Bound<'_, PyAny>) -> PyResult<Value> {
    let _nested = Nested::enter()?;
    let py = obj.py();
    if obj.is_none() {
        return Ok(Value::Null);
    }
    // `bool` is a subclass of `int`.
    if let Ok(b) = obj.cast::<PyBool>() {
        return Ok(Value::Bool(b.is_true()));
    }
    if let Ok(i) = obj.cast::<PyInt>() {
        return Ok(int_value(i));
    }
    if let Ok(f) = obj.cast::<PyFloat>() {
        return Ok(Value::Float64(f.value()));
    }
    if let Ok(s) = obj.cast::<PyString>() {
        return Ok(Value::String(s.extract::<String>()?.into_bytes()));
    }
    if let Some(b) = bytes_of(obj) {
        return Ok(Value::String(b));
    }
    // `datetime` is a subclass of `date`.
    if let Ok(dt) = obj.cast::<PyDateTime>() {
        let micros = timestamp_micros(dt)?;
        // A whole second is sent as such, which `DateTime` parameters take
        // too; a fraction only `DateTime64`'s do.
        if micros % 1_000_000 == 0 {
            return Ok(Value::DateTime {
                secs: micros / 1_000_000,
                tz: Some(Arc::from("UTC")),
            });
        }
        return Ok(Value::timestamp_micros(micros));
    }
    if let Ok(date) = obj.cast::<PyDate>() {
        return Ok(Value::date(date.extract()?));
    }
    if let Ok(delta) = obj.cast::<PyDelta>() {
        let micros = delta_micros(delta)?;
        let digits = if micros % 1_000_000 == 0 { 0 } else { 6 };
        return time_value(micros, digits).ok_or_else(out_of_range);
    }
    if let Ok(list) = obj.cast::<PyList>() {
        let items = list
            .iter()
            .map(|v| py_to_value(&v))
            .collect::<PyResult<_>>()?;
        return Ok(Value::Array(items));
    }
    if let Ok(tuple) = obj.cast::<PyTuple>() {
        let items = tuple
            .iter()
            .map(|v| py_to_value(&v))
            .collect::<PyResult<_>>()?;
        return Ok(Value::Tuple(items));
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        let mut entries = Vec::with_capacity(dict.len());
        for (k, v) in dict.iter() {
            entries.push((py_to_value(&k)?, py_to_value(&v)?));
        }
        return Ok(Value::Map(entries));
    }
    if obj.is_instance(decimal_class(py)?)? {
        return decimal_value(obj);
    }
    if obj.is_instance(uuid_class(py)?)? {
        let int: u128 = obj.getattr("int")?.extract()?;
        return Ok(Value::Uuid(uuid::Uuid::from_u128(int)));
    }
    if obj.is_instance(ipv4_class(py)?)? {
        let int: u32 = obj.call_method0("__int__")?.extract()?;
        return Ok(Value::Ipv4(Ipv4Addr::from(int)));
    }
    if obj.is_instance(ipv6_class(py)?)? {
        let int: u128 = obj.call_method0("__int__")?.extract()?;
        return Ok(Value::Ipv6(Ipv6Addr::from(int)));
    }
    if obj.is_instance(typed_class(py)?)? {
        let value = obj.getattr("value")?;
        let name: String = obj.getattr("type")?.extract()?;
        let ty = Type::parse(&name).map_err(|e| {
            ch_invalid(format!("Typed type {name:?} is not a ClickHouse type: {e}"))
        })?;
        return typed_value(&value, &ty)
            .map_err(|e| with_context(e, &format!("a value Typed as {name}")));
    }
    if let Ok(mapping) = obj.cast::<PyMapping>() {
        let mut entries = Vec::new();
        for item in mapping.items()?.iter() {
            let (k, v): (Bound<'_, PyAny>, Bound<'_, PyAny>) = item.extract()?;
            entries.push((py_to_value(&k)?, py_to_value(&v)?));
        }
        return Ok(Value::Map(entries));
    }
    Err(ch_invalid(format!(
        "a {} cannot be sent to ClickHouse",
        type_name(obj)
    )))
}

/// The name of a value's type, for errors.
fn type_name(obj: &Bound<'_, PyAny>) -> String {
    obj.get_type()
        .name()
        .map(|n| n.to_string())
        .unwrap_or_else(|_| "value".to_string())
}

/// Converts `obj` as a value of `ty`, where the type decides what to make
/// of it: JSON text of a dict, a tuple of a list, a timestamp's precision.
fn typed_value(obj: &Bound<'_, PyAny>, ty: &Type) -> PyResult<Value> {
    let _nested = Nested::enter()?;
    let py = obj.py();
    let mismatch = || {
        ch_invalid(format!(
            "a {} cannot be sent as ClickHouse type {ty}",
            type_name(obj)
        ))
    };
    match ty {
        Type::Nullable(inner) => {
            if obj.is_none() {
                Ok(Value::Null)
            } else {
                typed_value(obj, inner)
            }
        }
        Type::Json => match obj.cast::<PyString>() {
            Ok(s) => Ok(Value::Json(s.extract()?)),
            Err(_) => Ok(Value::Json(json_dumps(py)?.call1((obj,))?.extract()?)),
        },
        Type::Array(elem) => {
            let items = sequence(obj).ok_or_else(mismatch)?;
            let items = items
                .iter()
                .map(|v| typed_value(v, elem))
                .collect::<PyResult<_>>()?;
            Ok(Value::Array(items))
        }
        Type::Tuple(elems) => {
            let items = sequence(obj).ok_or_else(mismatch)?;
            if items.len() != elems.len() {
                return Err(ch_invalid(format!(
                    "tuple of {} values cannot be sent as ClickHouse type {ty}",
                    items.len()
                )));
            }
            let items = items
                .iter()
                .zip(elems)
                .map(|(v, (_, t))| typed_value(v, t))
                .collect::<PyResult<_>>()?;
            Ok(Value::Tuple(items))
        }
        Type::Map(kt, vt) => {
            let mapping = obj.cast::<PyMapping>().map_err(|_| mismatch())?;
            let mut entries = Vec::new();
            for item in mapping.items()?.iter() {
                let (k, v): (Bound<'_, PyAny>, Bound<'_, PyAny>) = item.extract()?;
                entries.push((typed_value(&k, kt)?, typed_value(&v, vt)?));
            }
            Ok(Value::Map(entries))
        }
        Type::DateTime(tz) => {
            let dt = obj.cast::<PyDateTime>().map_err(|_| mismatch())?;
            Ok(Value::DateTime {
                secs: timestamp_micros(dt)?.div_euclid(1_000_000),
                tz: tz.clone(),
            })
        }
        Type::DateTime64(precision, tz) => {
            let dt = obj.cast::<PyDateTime>().map_err(|_| mismatch())?;
            Ok(Value::DateTime64 {
                ticks: rescale(timestamp_micros(dt)?, 6, *precision).ok_or_else(out_of_range)?,
                precision: *precision,
                tz: tz.clone(),
            })
        }
        Type::Time | Type::Time64(_) => {
            let delta = obj.cast::<PyDelta>().map_err(|_| mismatch())?;
            let digits = match ty {
                Type::Time64(p) => *p,
                _ => 0,
            };
            time_value(delta_micros(delta)?, digits).ok_or_else(out_of_range)
        }
        Type::Float32 if obj.is_instance_of::<PyFloat>() || obj.is_instance_of::<PyInt>() => {
            Ok(Value::Float32(obj.extract::<f64>()? as f32))
        }
        Type::Decimal { .. } if obj.is_instance_of::<PyInt>() => {
            Ok(Value::Decimal(obj.str()?.extract()?))
        }
        Type::Decimal { .. } if obj.is_instance_of::<PyString>() => {
            decimal_value(&decimal_class(py)?.call1((obj,))?)
        }
        Type::Uuid if obj.is_instance_of::<PyString>() => {
            let s: String = obj.extract()?;
            let u = uuid::Uuid::parse_str(&s)
                .map_err(|e| ch_invalid(format!("{s:?} is not a UUID: {e}")))?;
            Ok(Value::Uuid(u))
        }
        Type::Ipv4 | Type::Ipv6 if obj.is_instance_of::<PyString>() => {
            let s: String = obj.extract()?;
            match ty {
                Type::Ipv4 => s.parse().map(Value::Ipv4),
                _ => s.parse().map(Value::Ipv6),
            }
            .map_err(|e| ch_invalid(format!("{s:?} is not an {ty} address: {e}")))
        }
        // An IPv4 address in an IPv6 column, as ClickHouse maps one.
        Type::Ipv6 if obj.is_instance(ipv4_class(py)?)? => {
            let int: u32 = obj.call_method0("__int__")?.extract()?;
            Ok(Value::Ipv6(Ipv4Addr::from(int).to_ipv6_mapped()))
        }
        _ => py_to_value(obj),
    }
}

/// A list's or tuple's items.
fn sequence<'py>(obj: &Bound<'py, PyAny>) -> Option<Vec<Bound<'py, PyAny>>> {
    if let Ok(list) = obj.cast::<PyList>() {
        return Some(list.iter().collect());
    }
    if let Ok(tuple) = obj.cast::<PyTuple>() {
        return Some(tuple.iter().collect());
    }
    None
}

/// An `int` as the narrowest of `Int64`, `UInt64`, `Int128` and `UInt128`
/// that holds it, or as decimal text for the 256-bit types.
fn int_value(i: &Bound<'_, PyInt>) -> Value {
    if let Ok(v) = i.extract::<i64>() {
        return Value::Int(v);
    }
    if let Ok(v) = i.extract::<u64>() {
        return Value::UInt(v);
    }
    if let Ok(v) = i.extract::<i128>() {
        return Value::Int128(v);
    }
    if let Ok(v) = i.extract::<u128>() {
        return Value::UInt128(v);
    }
    Value::BigInt(i.to_string())
}

fn bytes_of(obj: &Bound<'_, PyAny>) -> Option<Vec<u8>> {
    if let Ok(b) = obj.cast::<PyBytes>() {
        return Some(b.as_bytes().to_vec());
    }
    if let Ok(b) = obj.cast::<PyByteArray>() {
        return Some(b.to_vec());
    }
    if obj.is_instance_of::<PyMemoryView>() {
        return obj.call_method0("tobytes").ok()?.extract().ok();
    }
    None
}

/// A `decimal.Decimal` as its exact text in plain notation, which
/// ClickHouse's decimals parse; NaN and infinities have none.
fn decimal_value(obj: &Bound<'_, PyAny>) -> PyResult<Value> {
    if !obj.call_method0("is_finite")?.extract::<bool>()? {
        return Err(ch_invalid(format!(
            "cannot convert {} to a ClickHouse Decimal",
            obj.repr()?
        )));
    }
    let text: String = obj.call_method1("__format__", ("f",))?.extract()?;
    Ok(Value::Decimal(text))
}

/// A `datetime`'s microseconds since the epoch; a naive one is UTC.
fn timestamp_micros(dt: &Bound<'_, PyDateTime>) -> PyResult<i64> {
    let py = dt.py();
    let (local, offset) = match dt.get_tzinfo() {
        None => (dt.extract::<NaiveDateTime>()?, chrono::Duration::zero()),
        Some(_) => {
            // `utcoffset()` works for any tzinfo, where extracting a chrono
            // DateTime needs a fixed-offset `datetime.timezone`.
            let offset: chrono::Duration = dt.call_method0("utcoffset")?.extract()?;
            let kwargs = PyDict::new(py);
            kwargs.set_item("tzinfo", py.None())?;
            let local: NaiveDateTime = dt.call_method("replace", (), Some(&kwargs))?.extract()?;
            (local, offset)
        }
    };
    Ok((local - offset).and_utc().timestamp_micros())
}

fn delta_micros(delta: &Bound<'_, PyDelta>) -> PyResult<i64> {
    let d: chrono::Duration = delta.extract()?;
    d.num_microseconds()
        .ok_or_else(|| ch_invalid("timedelta is out of range for ClickHouse Time"))
}

/// Ticks of 10^-`from` seconds as ticks of 10^-`to`, rounding toward
/// negative infinity; none when they don't fit.
///
/// Without Python in its signature, as [`time_value`]: the crate's Rust
/// tests can't link Python's symbols.
fn rescale(ticks: i64, from: u8, to: u8) -> Option<i64> {
    if to >= from {
        10i64
            .checked_pow(u32::from(to - from))
            .and_then(|f| ticks.checked_mul(f))
    } else {
        10i64
            .checked_pow(u32::from(from - to))
            .map(|f| ticks.div_euclid(f))
    }
}

fn out_of_range() -> PyErr {
    ch_invalid("timestamp is out of range for the target precision")
}

/// A duration as a `Time` (`digits` 0) or `Time64(digits)` value.
fn time_value(micros: i64, digits: u8) -> Option<Value> {
    if digits == 0 {
        return Some(Value::Time(micros.div_euclid(1_000_000)));
    }
    Some(Value::Time64 {
        ticks: rescale(micros, 6, digits)?,
        precision: digits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(v: &Value) -> String {
        String::from_utf8(v.to_param_text()).unwrap()
    }

    #[test]
    fn time_text() {
        assert_eq!(text(&time_value(3_600_000_000, 0).unwrap()), "01:00:00");
        assert_eq!(
            text(&time_value(-5_250_000, 6).unwrap()),
            "-00:00:05.250000"
        );
        assert_eq!(
            text(&time_value(360_000_000_000, 3).unwrap()),
            "100:00:00.000"
        );
        assert_eq!(
            text(&time_value(1_500_000, 9).unwrap()),
            "00:00:01.500000000"
        );
    }

    #[test]
    fn rescaled() {
        assert_eq!(rescale(1_500_000, 6, 3).unwrap(), 1_500);
        assert_eq!(rescale(-1, 6, 0).unwrap(), -1);
        assert_eq!(rescale(15, 6, 9).unwrap(), 15_000);
        assert!(rescale(i64::MAX, 6, 9).is_none());
    }
}
