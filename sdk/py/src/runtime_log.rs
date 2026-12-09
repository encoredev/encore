//! The runtime's own log lines, for Python's `logging`, and the Encore log
//! format's encoder for its handler.

use std::sync::Mutex;
use std::time::Duration;

use encore_sdk_core::log::{HostRecord, Line, Relay};
use encore_sdk_core::telemetry::{SpanContext, SpanContextExt};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};

/// How many lines wait for the handler; more are dropped.
const QUEUE_CAPACITY: usize = 1024;

/// The relay to the current handler.
static RELAY: Mutex<Option<Relay>> = Mutex::new(None);

/// Hands the runtime's own log lines to `handler(level, target, message,
/// fields_json, span_ctx)`, or drops them for `None`: `level` 1 ERROR to 5
/// TRACE, `fields_json` a JSON object of key-values (`exception.*`
/// included), `span_ctx` the current span's 25-byte context or `None`.
/// Lines logged before the first call are handed over first. The handler
/// runs on a dedicated thread; its exceptions are unraisable. Up to 1024
/// lines wait for it; more are dropped, counted by `flush_runtime_log`.
#[pyfunction]
#[pyo3(signature = (handler) -> "None")]
pub fn set_runtime_log_handler(handler: Option<Py<PyAny>>) -> PyResult<()> {
    let mut relay = RELAY.lock().unwrap_or_else(|p| p.into_inner());
    let Some(handler) = handler else {
        encore_sdk_core::log::set_handler(None);
        *relay = None;
        return Ok(());
    };
    // A thread, not the logging one, takes the GIL: a line logged while
    // Python waits on the runtime must not wait for Python.
    // Lines logged once the interpreter is exiting are dropped.
    let next = Relay::spawn("encore-runtime-log", QUEUE_CAPACITY, move |line| {
        crate::aio::attach(|py| call(py, &handler, line));
    })?;
    encore_sdk_core::log::set_handler(Some(next.handler()));
    *relay = Some(next);
    Ok(())
}

/// Waits, up to `timeout` seconds, for the handler to take the lines queued
/// so far. Returns how many lines it lost: dropped on a full queue, and
/// still queued at the timeout.
#[pyfunction]
#[pyo3(signature = (timeout) -> "int")]
pub fn flush_runtime_log(py: Python<'_>, timeout: f64) -> u64 {
    let relay = RELAY.lock().unwrap_or_else(|p| p.into_inner());
    let Some(relay) = relay.as_ref() else {
        return 0;
    };
    let timeout = Duration::try_from_secs_f64(timeout).unwrap_or_default();
    // The handler takes the GIL.
    py.detach(|| relay.flush(timeout));
    relay.dropped() + relay.pending()
}

fn call(py: Python<'_>, handler: &Py<PyAny>, line: Line) {
    let fields = serde_json::to_string(&line.fields).unwrap_or_else(|_| "{}".into());
    let ctx = line.trace.map(|t| {
        let sc = SpanContext::new(
            t.trace_id,
            t.span_id,
            t.trace_flags.unwrap_or_default(),
            false,
            Default::default(),
        );
        PyBytes::new(py, &sc.to_bytes())
    });
    let args = (line.level as u8, line.target, line.message, fields, ctx);
    if let Err(err) = handler.call1(py, args) {
        err.write_unraisable(py, None);
    }
}

/// One log record as a line in the Encore log format, without the newline,
/// for the `logging` handler to print: `level` the OpenTelemetry severity
/// number (1–24; 0 none), `time_unix_nanos` 0 for now, `span_ctx` the
/// span's 25-byte context, `exception_*` the exception (the stack trace in
/// Python's format), `code_*` the caller, `runtime_target` the runtime
/// module of a line of the runtime's own (logged under the runtime's logger,
/// in place of `logger`), `attrs_json` a JSON object of the user's
/// attributes. `None`, an empty string, and 0 are none. An attribute named
/// like a reserved key is that field when valid, `raw.<key>` otherwise; one
/// named like a key of the record's own fields is `raw.<key>`. Needs no
/// runtime.
#[pyfunction]
#[pyo3(signature = (
    level,
    time_unix_nanos,
    message,
    *,
    logger = None,
    span_ctx = None,
    exception_type = None,
    exception_message = None,
    exception_stacktrace = None,
    code_function = None,
    code_file = None,
    code_line = 0,
    code_column = 0,
    runtime_target = None,
    attrs_json = None,
) -> "str")]
#[allow(clippy::too_many_arguments)]
pub fn encode_log<'py>(
    py: Python<'py>,
    level: u8,
    time_unix_nanos: u64,
    message: &str,
    logger: Option<&str>,
    span_ctx: Option<&[u8]>,
    exception_type: Option<&str>,
    exception_message: Option<&str>,
    exception_stacktrace: Option<&str>,
    code_function: Option<&str>,
    code_file: Option<&str>,
    code_line: u32,
    code_column: u32,
    runtime_target: Option<&str>,
    attrs_json: Option<&str>,
) -> Bound<'py, PyString> {
    let line = encore_sdk_core::log::encode(&HostRecord {
        level,
        time_unix_nanos,
        message: Some(message.as_bytes()),
        logger: bytes(logger),
        span_ctx,
        exception_type: bytes(exception_type),
        exception_message: bytes(exception_message),
        exception_stacktrace: bytes(exception_stacktrace),
        code_function: bytes(code_function),
        code_file: bytes(code_file),
        code_line,
        code_column,
        runtime_target: bytes(runtime_target),
        attrs_json: bytes(attrs_json),
    });
    // The encoder writes UTF-8.
    let line = std::str::from_utf8(&line).unwrap_or_default();
    PyString::new(py, line.strip_suffix('\n').unwrap_or(line))
}

fn bytes(s: Option<&str>) -> &[u8] {
    s.unwrap_or_default().as_bytes()
}
