//! Typed Python Redis bindings over the shared core client.
//!
//! Command definitions mark every database key separately from ordinary arguments.
//! The core removes the prefix from the keys the pops and stream reads reply
//! with; a SCAN's keys are unprefixed here.
//!
//! A `RedisDatabase` runs its commands in one of three modes: on the pool, on a
//! connection taken out of it (`acquire`), or queued on a batch (`batch`), where
//! each command method queues its command synchronously and returns its index,
//! and `execute_batch` runs them all. Every typed command works in each.
//! JSON arguments are JSON-encoded strings; JSON replies retain their RESP shape
//! (bytes, numbers, lists, or None), leaving document decoding to the public SDK.

use std::sync::{Arc, OnceLock};

use crate::aio::future_into_py;
use encore_sdk_core::cache::{
    self as core,
    redis::{FromRedisValue, Value},
};
use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt as _;
use futures::FutureExt as _;
use pyo3::{
    IntoPyObjectExt,
    exceptions::PyValueError,
    prelude::*,
    sync::PyOnceLock,
    types::{PyBytes, PyDict, PyList, PyTuple, PyType},
};

use crate::{error::to_pyerr, telemetry::parent_context};

#[pyclass(skip_from_py_object)]
#[derive(Clone)]
pub struct RedisDatabase {
    state: Arc<RedisState>,
    /// What the handle may do, which decides the client its commands run on.
    access: core::Access,
    mode: Mode,
}

/// Where a handle's commands run.
#[derive(Clone)]
enum Mode {
    Pool,
    /// On a connection taken out of the pool; `None` once released.
    Conn(Held),
    Batch(Arc<Batch>),
}

type Held = Arc<tokio::sync::Mutex<Option<core::Connection>>>;

/// The commands queued on a pipeline or a transaction, each with how its reply
/// converts, and the connection it runs on, if not the pool's.
struct Batch {
    queued: std::sync::Mutex<Vec<(core::Command, Reply)>>,
    on: Option<Held>,
}

struct RedisState {
    /// The database the client is made for; `None` for a test's, whose
    /// client its scope made.
    inner: Option<Arc<dyn core::Cluster>>,
    client: OnceLock<Result<core::Client, String>>,
    /// The clients of its read handles, made from `client`:
    /// [`core::Access::Read`]'s, then [`core::Access::ReadPrimary`]'s.
    readers: [OnceLock<Result<core::Client, String>>; 2],
}

impl RedisDatabase {
    pub fn new(inner: Arc<dyn core::Cluster>) -> Self {
        Self {
            state: Arc::new(RedisState {
                inner: Some(inner),
                client: OnceLock::new(),
                readers: Default::default(),
            }),
            access: core::Access::ReadWrite,
            mode: Mode::Pool,
        }
    }

    /// A handle on the database `client` is for: a test's instance of it.
    pub fn from_client(client: core::Client) -> Self {
        Self {
            state: Arc::new(RedisState {
                inner: None,
                client: OnceLock::from(Ok(client)),
                readers: Default::default(),
            }),
            access: core::Access::ReadWrite,
            mode: Mode::Pool,
        }
    }

    /// Whether the handle can only read.
    fn read_only(&self) -> bool {
        self.access != core::Access::ReadWrite
    }

    /// The client the handle's commands run on: for a read handle, one that
    /// refuses writes, on the database's read-only pool if its runtime config
    /// has one (see [`core::Client::with_access`]).
    fn client(&self) -> PyResult<&core::Client> {
        let slot = match self.access {
            core::Access::ReadWrite => return self.own_client(),
            core::Access::Read => &self.state.readers[0],
            core::Access::ReadPrimary => &self.state.readers[1],
        };
        let own = self.own_client()?;
        slot.get_or_init(|| {
            own.with_access(self.access)
                .map_err(|e| format!("failed to create Redis client: {e}"))
        })
        .as_ref()
        .map_err(to_pyerr)
    }

    /// The database's own client, which reads and writes.
    fn own_client(&self) -> PyResult<&core::Client> {
        self.state
            .client
            .get_or_init(|| match &self.state.inner {
                Some(inner) => inner
                    .client()
                    .map_err(|e| format!("failed to create Redis client: {e}")),
                None => Err("the Redis database has no client".to_string()),
            })
            .as_ref()
            .map_err(to_pyerr)
    }

    fn execute<'py>(
        &self,
        py: Python<'py>,
        command: core::Command,
        reply: Reply,
        source: Option<&[u8]>,
        blocking: bool,
    ) -> PyResult<Bound<'py, PyAny>> {
        // The core refuses a raw command that writes through a read handle.
        let command = match self.read_only() && command.is_raw() {
            true => command.read_only(),
            false => command,
        };
        if self.read_only() && !command.is_raw() && command.is_write() {
            return Err(to_pyerr(
                "cannot execute a write through a read-only Redis handle",
            ));
        }
        let database = self.clone();
        let parent = parent_context(source);
        match &self.mode {
            Mode::Batch(batch) => {
                if blocking || command.blocks() {
                    return Err(PyValueError::new_err(format!(
                        "{} is a blocking command and can't be queued in a pipeline or transaction",
                        command.name().to_ascii_uppercase()
                    )));
                }
                let mut queued = batch.queued.lock().unwrap();
                queued.push((command, reply));
                (queued.len() - 1).into_bound_py_any(py)
            }
            Mode::Pool => future_into_py(
                py,
                async move {
                    let client = database.client()?;
                    let value = if blocking {
                        client.execute_blocking(&command).await
                    } else {
                        client.execute(&command).await
                    }
                    .map_err(redis_err)?;
                    crate::aio::attach_or_err(|py| reply.convert(py, value, client.key_prefix()))
                }
                .with_context(parent),
            ),
            Mode::Conn(held) => {
                let held = held.clone();
                future_into_py(
                    py,
                    async move {
                        let value = {
                            let mut conn = held.lock().await;
                            held_conn(&mut conn)?
                                .execute(&command)
                                .await
                                .map_err(redis_err)?
                        };
                        let prefix = database.client()?.key_prefix();
                        crate::aio::attach_or_err(|py| reply.convert(py, value, prefix))
                    }
                    .with_context(parent),
                )
            }
        }
    }

    /// The connection a held handle runs on, if it still holds one.
    fn held(&self) -> PyResult<Held> {
        match &self.mode {
            Mode::Conn(held) => Ok(held.clone()),
            _ => Err(to_pyerr("handle is not an acquired connection")),
        }
    }

    fn subscribe<'py>(
        &self,
        py: Python<'py>,
        channels: Vec<String>,
        patterns: Vec<String>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if channels.is_empty() && patterns.is_empty() {
            return Err(PyValueError::new_err(
                "at least one channel or pattern is required",
            ));
        }
        if !matches!(self.mode, Mode::Pool) {
            return Err(PyValueError::new_err(
                "subscriptions must be created on a database handle, not in a batch or on an acquired connection",
            ));
        }
        let database = self.clone();
        let parent = parent_context(source);
        future_into_py(
            py,
            async move {
                let channels: Vec<_> = channels.into_iter().map(String::into_bytes).collect();
                let patterns: Vec<_> = patterns.into_iter().map(String::into_bytes).collect();
                let sub = database
                    .client()?
                    .subscribe(&channels, &patterns)
                    .await
                    .map_err(to_pyerr)?;
                Ok(RedisSubscription::new(sub))
            }
            .with_context(parent),
        )
    }
}

/// Converts replies explicitly; binary strings never become lists of integers.
#[derive(Clone, Copy)]
enum Reply {
    Raw,
    None,
    Bool,
    Int,
    Float,
    OptionalFloat,
    OptionalInt,
    Text,
    Bytes,
    OptionalBytes,
    BytesList,
    OptionalBytesList,
    Bools,
    Hash,
    Scored,
    Scan,
    MemberScan,
    HashScan,
    SortedScan,
    Streams,
    /// A blocking pop's `[key, element]`, `None` once it timed out.
    Popped,
    /// `[key, [element ...]]`.
    PoppedMany,
    /// `[key, member, score]`.
    PoppedScored,
    /// `[key, [[member, score] ...]]`.
    PoppedScoredMany,
    /// BITFIELD's integers, `None` for one an overflow stopped.
    OptionalIntList,
}

impl Reply {
    fn convert(self, py: Python<'_>, value: Value, prefix: Option<&str>) -> PyResult<Py<PyAny>> {
        macro_rules! typed {
            ($ty:ty) => {
                <$ty>::from_redis_value(value)
                    .map_err(to_pyerr)?
                    .into_py_any(py)
            };
        }
        match self {
            Self::None => {
                <()>::from_redis_value(value).map_err(to_pyerr)?;
                Ok(py.None())
            }
            Self::Bool => typed!(bool),
            Self::Int => typed!(i64),
            Self::Float => typed!(f64),
            Self::OptionalFloat => typed!(Option<f64>),
            Self::OptionalInt => typed!(Option<i64>),
            Self::Text => typed!(String),
            Self::Bytes => Ok(PyBytes::new(
                py,
                &Vec::<u8>::from_redis_value(value).map_err(to_pyerr)?,
            )
            .into_any()
            .unbind()),
            Self::OptionalBytes => {
                match Option::<Vec<u8>>::from_redis_value(value).map_err(to_pyerr)? {
                    Some(bytes) => Ok(PyBytes::new(py, &bytes).into_any().unbind()),
                    None => Ok(py.None()),
                }
            }
            Self::BytesList => {
                let bytes = Vec::<Vec<u8>>::from_redis_value(value).map_err(to_pyerr)?;
                Ok(PyList::new(py, bytes.iter().map(|b| PyBytes::new(py, b)))?
                    .into_any()
                    .unbind())
            }
            Self::OptionalBytesList => {
                let bytes = Vec::<Option<Vec<u8>>>::from_redis_value(value).map_err(to_pyerr)?;
                let items = bytes.iter().map(|b| {
                    b.as_ref()
                        .map_or_else(|| py.None(), |b| PyBytes::new(py, b).into_any().unbind())
                });
                Ok(PyList::new(py, items)?.into_any().unbind())
            }
            Self::Bools => typed!(Vec<bool>),
            Self::Hash => {
                let pairs = Vec::<(Vec<u8>, Vec<u8>)>::from_redis_value(value).map_err(to_pyerr)?;
                let dict = PyDict::new(py);
                for (k, v) in pairs {
                    dict.set_item(PyBytes::new(py, &k), PyBytes::new(py, &v))?;
                }
                Ok(dict.into_any().unbind())
            }
            Self::Scored => {
                let pairs = Vec::<(Vec<u8>, f64)>::from_redis_value(value).map_err(to_pyerr)?;
                let list = PyList::empty(py);
                for (member, score) in pairs {
                    list.append((PyBytes::new(py, &member), score))?;
                }
                Ok(list.into_any().unbind())
            }
            Self::Scan | Self::MemberScan | Self::HashScan | Self::SortedScan => {
                let (cursor, mut items) =
                    <(u64, Value)>::from_redis_value(value).map_err(to_pyerr)?;
                if matches!(self, Self::Scan)
                    && let Value::Array(keys) = &mut items
                {
                    for key in keys {
                        strip_key(key, prefix);
                    }
                }
                let kind = match self {
                    Self::HashScan => Self::Hash,
                    Self::SortedScan => Self::Scored,
                    _ => Self::BytesList,
                };
                (cursor, kind.convert(py, items, None)?).into_py_any(py)
            }
            // The core has removed the prefix from the streams' keys.
            Self::Streams => raw_reply(py, value),
            Self::Popped => {
                match Option::<(String, Vec<u8>)>::from_redis_value(value).map_err(to_pyerr)? {
                    Some((key, value)) => (key, PyBytes::new(py, &value)).into_py_any(py),
                    None => Ok(py.None()),
                }
            }
            Self::PoppedMany => {
                match Option::<(String, Vec<Vec<u8>>)>::from_redis_value(value).map_err(to_pyerr)? {
                    Some((key, values)) => {
                        let values = PyList::new(py, values.iter().map(|v| PyBytes::new(py, v)))?;
                        (key, values).into_py_any(py)
                    }
                    None => Ok(py.None()),
                }
            }
            Self::PoppedScored => {
                match Option::<(String, Vec<u8>, f64)>::from_redis_value(value).map_err(to_pyerr)? {
                    Some((key, member, score)) => {
                        (key, PyBytes::new(py, &member), score).into_py_any(py)
                    }
                    None => Ok(py.None()),
                }
            }
            Self::PoppedScoredMany => {
                match Option::<(String, Vec<(Vec<u8>, f64)>)>::from_redis_value(value)
                    .map_err(to_pyerr)?
                {
                    Some((key, members)) => {
                        let list = PyList::empty(py);
                        for (member, score) in members {
                            list.append((PyBytes::new(py, &member), score))?;
                        }
                        (key, list).into_py_any(py)
                    }
                    None => Ok(py.None()),
                }
            }
            Self::OptionalIntList => typed!(Vec<Option<i64>>),
            Self::Raw => raw_reply(py, value),
        }
    }
}

/// The connection `conn` holds, or the error of using one released.
fn held_conn(conn: &mut Option<core::Connection>) -> PyResult<&mut core::Connection> {
    conn.as_mut()
        .ok_or_else(|| to_pyerr("connection has already been released to the pool"))
}

/// The Python error a failed command is: the server's rejection as an
/// `encore.storage.redis.ServerError` with its code, a command the core
/// refused to send as an `encore.storage.redis.CommandRefused`, anything else
/// an `EncoreError`.
fn redis_err(err: core::OpError) -> PyErr {
    match &err.source {
        core::Error::Refused(why) => command_refused(why.clone()),
        core::Error::Redis(redis) => match core::wire::server_message(redis) {
            Some(message) => server_error(message),
            None => to_pyerr(err),
        },
        _ => to_pyerr(err),
    }
}

/// An `encore.storage.redis.ServerError` with the server's message, and its
/// code as `code`.
fn server_error(message: String) -> PyErr {
    static SERVER_ERROR: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    let code = message.split_whitespace().next().unwrap_or_default();
    sdk_error(&SERVER_ERROR, "ServerError", &message, Some(code))
}

/// An `encore.storage.redis.CommandRefused` saying why.
fn command_refused(why: String) -> PyErr {
    static COMMAND_REFUSED: PyOnceLock<Py<PyType>> = PyOnceLock::new();
    sdk_error(&COMMAND_REFUSED, "CommandRefused", &why, None)
}

/// The error class `name` of `encore.storage.redis` made with `message` and,
/// if given, `code`; an `EncoreError` with the message should that class not
/// be importable or the interpreter be exiting.
fn sdk_error(
    class: &PyOnceLock<Py<PyType>>,
    name: &str,
    message: &str,
    code: Option<&str>,
) -> PyErr {
    let made = crate::aio::attach(|py| -> PyResult<PyErr> {
        let kwargs = PyDict::new(py);
        if let Some(code) = code {
            kwargs.set_item("code", code)?;
        }
        let err = class
            .import(py, "encore.storage.redis", name)?
            .call((message,), Some(&kwargs))?;
        Ok(PyErr::from_value(err))
    });
    match made {
        Some(Ok(err)) => err,
        _ => to_pyerr(message),
    }
}

/// A timeout in seconds, as the blocking pops take one.
fn timeout_arg(timeout: f64) -> PyResult<String> {
    if !timeout.is_finite() || timeout < 0.0 {
        return Err(PyValueError::new_err(
            "timeout must be a non-negative number of seconds",
        ));
    }
    Ok(format!("{timeout}"))
}

fn strip_key(value: &mut Value, prefix: Option<&str>) {
    if let (Value::BulkString(key), Some(prefix)) = (value, prefix)
        && key.starts_with(prefix.as_bytes())
    {
        key.drain(..prefix.len());
    }
}

fn raw_reply(py: Python<'_>, value: Value) -> PyResult<Py<PyAny>> {
    match value {
        Value::Nil => Ok(py.None()),
        Value::Int(v) => v.into_py_any(py),
        Value::Double(v) => v.into_py_any(py),
        Value::Boolean(v) => v.into_py_any(py),
        Value::BulkString(v) => Ok(PyBytes::new(py, &v).into_any().unbind()),
        Value::SimpleString(v) => Ok(PyBytes::new(py, v.as_bytes()).into_any().unbind()),
        Value::Okay => Ok(PyBytes::new(py, b"OK").into_any().unbind()),
        Value::Array(values) | Value::Set(values) => {
            let values = values
                .into_iter()
                .map(|v| raw_reply(py, v))
                .collect::<PyResult<Vec<_>>>()?;
            Ok(PyList::new(py, values)?.into_any().unbind())
        }
        Value::Map(values) => {
            let dict = PyDict::new(py);
            for (key, value) in values {
                dict.set_item(raw_reply(py, key)?, raw_reply(py, value)?)?;
            }
            Ok(dict.into_any().unbind())
        }
        Value::Attribute { data, .. } => raw_reply(py, *data),
        Value::VerbatimString { text, .. } => {
            Ok(PyBytes::new(py, text.as_bytes()).into_any().unbind())
        }
        other => Err(to_pyerr(format!("unsupported Redis reply: {other:?}"))),
    }
}

fn add_keys(mut cmd: core::Command, values: Vec<String>) -> PyResult<core::Command> {
    if values.is_empty() {
        return Err(PyValueError::new_err("keys must not be empty"));
    }
    for value in values {
        cmd = cmd.key(value.into_bytes());
    }
    Ok(cmd)
}
fn blobs(mut cmd: core::Command, values: Vec<Bound<'_, PyBytes>>) -> PyResult<core::Command> {
    if values.is_empty() {
        return Err(PyValueError::new_err("values must not be empty"));
    }
    for value in values {
        cmd = cmd.arg(value.as_bytes());
    }
    Ok(cmd)
}
fn strings(mut cmd: core::Command, values: Vec<String>) -> PyResult<core::Command> {
    if values.is_empty() {
        return Err(PyValueError::new_err("values must not be empty"));
    }
    for value in values {
        cmd = cmd.arg(value.into_bytes());
    }
    Ok(cmd)
}
fn choice(value: &str, choices: &[&str]) -> PyResult<String> {
    let value = value.to_ascii_uppercase();
    if !choices.contains(&value.as_str()) {
        return Err(PyValueError::new_err(format!(
            "expected one of {choices:?}"
        )));
    }
    Ok(value)
}
fn option(mut cmd: core::Command, name: &str, value: Option<impl ToString>) -> core::Command {
    if let Some(value) = value {
        cmd = cmd.arg(name).arg(value.to_string());
    }
    cmd
}
fn scan(cmd: core::Command, pattern: Option<String>, count: Option<u64>) -> core::Command {
    option(option(cmd, "MATCH", pattern), "COUNT", count)
}
fn count_reply(count: Option<i64>) -> Reply {
    if count.is_some() {
        Reply::BytesList
    } else {
        Reply::OptionalBytes
    }
}

// Expand complete methods before PyO3 inspects the impl. Each definition retains
// its Python signature, argument types, command construction, and reply contract.
macro_rules! commands {
    ($($(#[$meta:meta])* fn $name:ident($($arg:ident: $ty:ty),* $(,)?) => $reply:expr $(, blocking = $blocking:expr)?; $body:block)* @extra $($extra:item)*) => {
        #[pymethods]
        impl RedisDatabase {
            $(
                $(#[$meta])*
                // Preserve Python's keyword options and PyO3's context parameters.
                #[allow(clippy::too_many_arguments)]
                fn $name<'py>(&self, py: Python<'py>, $($arg: $ty,)* source: Option<&[u8]>) -> PyResult<Bound<'py, PyAny>> {
                    let command: core::Command = $body;
                    self.execute(py, command, $reply, source, false $(|| $blocking)?)
                }
            )*
            $($extra)*
        }
    };
}

include!("redis/commands.rs");

/// A dedicated Pub/Sub connection. close() interrupts a pending receive.
#[pyclass(skip_from_py_object)]
#[derive(Clone)]
pub struct RedisSubscription {
    inner: Arc<tokio::sync::Mutex<Option<Subscriber>>>,
    closed: tokio::sync::watch::Sender<bool>,
}

struct Subscriber {
    stream: core::Subscription,
    inline_reads: usize,
    inline_bytes: usize,
}

fn message_tuple<'py>(py: Python<'py>, msg: core::Message) -> PyResult<Bound<'py, PyTuple>> {
    PyTuple::new(
        py,
        [
            PyBytes::new(py, &msg.channel),
            PyBytes::new(py, &msg.payload),
        ],
    )
}

impl RedisSubscription {
    fn new(stream: core::Subscription) -> Self {
        let (closed, _) = tokio::sync::watch::channel(false);
        Self {
            inner: Arc::new(tokio::sync::Mutex::new(Some(Subscriber {
                stream,
                inline_reads: 0,
                inline_bytes: 0,
            }))),
            closed,
        }
    }
}

#[pymethods]
impl RedisSubscription {
    #[pyo3(signature = () -> "typing.Awaitable[typing.Optional[tuple[bytes, bytes]]]")]
    fn receive<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        // Find the running loop before consuming anything from the queue.
        let event_loop = pyo3_async_runtimes::tokio::get_current_loop(py)?;
        let mut guard = self.inner.clone().try_lock_owned().ok();
        if let Some(slot) = &mut guard
            && let Some(sub) = slot.as_mut()
            && !*self.closed.borrow()
            && sub.inline_reads < 16
            && sub.inline_bytes < 128 * 1024
        {
            // The socket reader queues messages in the background. Complete a
            // ready receive on this loop, periodically yielding for other tasks
            // and cancellation. Limit both the number of reads and bytes copied.
            if let Some(message) = sub.stream.next().now_or_never() {
                if let Some(msg) = &message {
                    sub.inline_reads += 1;
                    sub.inline_bytes += msg.channel.len() + msg.payload.len();
                } else {
                    slot.take();
                }
                drop(guard);
                let future = event_loop.call_method0(pyo3::intern!(py, "create_future"))?;
                let result = message.map(|msg| message_tuple(py, msg)).transpose()?;
                future.call_method1(pyo3::intern!(py, "set_result"), (result,))?;
                return Ok(future);
            }
        }

        // Keep our place if the queue was empty or it is time to yield.
        let inner = self.inner.clone();
        let mut closed = self.closed.subscribe();
        future_into_py(py, async move {
            let mut slot = match guard {
                Some(guard) => guard,
                None => inner.lock_owned().await,
            };
            let Some(sub) = slot.as_mut() else {
                return Ok(None);
            };
            sub.inline_reads = 0;
            sub.inline_bytes = 0;
            let message = tokio::select! {
                biased;
                _ = closed.wait_for(|closed| *closed) => None,
                message = sub.stream.next() => message,
            };
            if message.is_none() {
                slot.take();
            }
            drop(slot);
            message
                .map(|msg| crate::aio::attach_or_err(|py| Ok(message_tuple(py, msg)?.unbind())))
                .transpose()
        })
    }

    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.closed.send_replace(true);
        let inner = self.inner.clone();
        future_into_py(py, async move {
            inner.lock().await.take();
            // `()` would resolve to an empty tuple, not None.
            crate::aio::attach_or_err(|py| Ok(py.None()))
        })
    }
}

fn geo_options(
    mut cmd: core::Command,
    count: Option<u64>,
    any: bool,
    order: Option<String>,
    withcoord: bool,
    withdist: bool,
    withhash: bool,
) -> PyResult<core::Command> {
    if any && count.is_none() {
        return Err(PyValueError::new_err("any requires count"));
    }
    cmd = option(cmd, "COUNT", count);
    if any {
        cmd = cmd.arg("ANY");
    }
    if let Some(order) = order {
        cmd = cmd.arg(choice(&order, &["ASC", "DESC"])?);
    }
    if withcoord {
        cmd = cmd.arg("WITHCOORD");
    }
    if withdist {
        cmd = cmd.arg("WITHDIST");
    }
    if withhash {
        cmd = cmd.arg("WITHHASH");
    }
    Ok(cmd)
}

struct GeoSearchArea<'a> {
    radius: Option<f64>,
    width: Option<f64>,
    height: Option<f64>,
    unit: &'a str,
}

fn geo_search(
    mut cmd: core::Command,
    member: Option<Bound<'_, PyBytes>>,
    longitude: Option<f64>,
    latitude: Option<f64>,
    area: GeoSearchArea<'_>,
) -> PyResult<core::Command> {
    let GeoSearchArea {
        radius,
        width,
        height,
        unit,
    } = area;
    match (member, longitude, latitude) {
        (Some(member), None, None) => cmd = cmd.arg("FROMMEMBER").arg(member.as_bytes()),
        (None, Some(lon), Some(lat)) => {
            cmd = cmd
                .arg("FROMLONLAT")
                .arg(lon.to_string())
                .arg(lat.to_string())
        }
        _ => {
            return Err(PyValueError::new_err(
                "provide either member or both longitude and latitude",
            ));
        }
    }
    match (radius, width, height) {
        (Some(radius), None, None) => cmd = cmd.arg("BYRADIUS").arg(radius.to_string()),
        (None, Some(width), Some(height)) => {
            cmd = cmd
                .arg("BYBOX")
                .arg(width.to_string())
                .arg(height.to_string())
        }
        _ => {
            return Err(PyValueError::new_err(
                "provide either radius or both width and height",
            ));
        }
    }
    Ok(cmd.arg(choice(unit, &["M", "KM", "MI", "FT"])?.to_ascii_lowercase()))
}

fn stream_trim(
    mut cmd: core::Command,
    maxlen: Option<u64>,
    minid: Option<String>,
    approximate: bool,
    limit: Option<u64>,
) -> PyResult<core::Command> {
    if maxlen.is_some() && minid.is_some() {
        return Err(PyValueError::new_err(
            "maxlen and minid are mutually exclusive",
        ));
    }
    let threshold = match (maxlen, minid) {
        (Some(n), None) => {
            cmd = cmd.arg("MAXLEN");
            n.to_string()
        }
        (None, Some(id)) => {
            cmd = cmd.arg("MINID");
            id
        }
        _ => {
            if approximate || limit.is_some() {
                return Err(PyValueError::new_err(
                    "trim options require maxlen or minid",
                ));
            }
            return Ok(cmd);
        }
    };
    if limit.is_some() && !approximate {
        return Err(PyValueError::new_err("limit requires approximate trimming"));
    }
    cmd = cmd.arg(if approximate { "~" } else { "=" }).arg(threshold);
    Ok(option(cmd, "LIMIT", limit))
}
