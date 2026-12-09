//! Gateway Middleware, for a gateway program: the binding of the SDK core's
//! gateway variant (`encore_sdk_core_gateway::host`), which `encore.gateway`
//! drives. Built with the `gateway` feature, into the runtime's gateway
//! variant, which the loader loads for a gateway program.
//!
//! The host queues each hook a Middleware takes as an event. Python pulls
//! them ([`gateway_next`]), as objects of their own, and answers the
//! `request` and `response` events that await an answer
//! ([`gateway_continue`], [`gateway_respond`], [`gateway_response_edits`],
//! [`gateway_fail`]): the C ABI's packed buffers, unpacked.

use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

use encore_gateway::middleware::{
    AttributeValue, Completed, Continue, Decision, HeaderEdit, Hooks, Rejection, RequestView,
    cookies,
};
use encore_gateway::program::ProgramEnv;
use encore_sdk_core_gateway::host::{Events, Host};
use encore_sdk_core_gateway::packed::{Event, Payload, Reply};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyFloat, PyInt, PyString};

use crate::error::to_pyerr;
use crate::runtime::Runtime;

/// The process's gateway program.
fn host() -> &'static Host {
    static HOST: OnceLock<Host> = OnceLock::new();
    HOST.get_or_init(Host::new)
}

/// A request, as a Middleware is shown it: all of its headers, query
/// parameters and cookies, kept in Rust and handed to Python only as a hook
/// reads them, so what a hook does not read costs it nothing.
#[pyclass(frozen, module = "_encore_runtime")]
pub struct GatewayView {
    view: RequestView,
}

#[pymethods]
impl GatewayView {
    /// The gateway serving it.
    #[getter]
    fn gateway(&self) -> &str {
        &self.view.gateway
    }

    /// The service it is routed to.
    #[getter]
    fn service(&self) -> &str {
        &self.view.service
    }

    /// The template of the route it matched.
    #[getter]
    fn route(&self) -> &str {
        &self.view.route
    }

    #[getter]
    fn method(&self) -> &str {
        &self.view.method
    }

    /// As it arrived: not percent-decoded.
    #[getter]
    fn path(&self) -> &str {
        &self.view.path
    }

    #[getter]
    fn host(&self) -> Option<&str> {
        self.view.host.as_deref()
    }

    #[getter]
    fn client_ip(&self) -> Option<String> {
        self.view.client_ip.map(|ip| ip.to_string())
    }

    #[getter]
    fn traceparent(&self) -> Option<&str> {
        self.view.trace.as_ref().map(|t| t.traceparent.as_str())
    }

    #[getter]
    fn tracestate(&self) -> Option<&str> {
        self.view
            .trace
            .as_ref()
            .and_then(|t| t.tracestate.as_deref())
    }

    /// The Request Context fields earlier Middleware set, by name, each
    /// encoded as it travels: base64url of its JSON.
    #[getter]
    fn context(&self) -> Vec<(String, String)> {
        self.view.context.clone()
    }

    /// The route's path parameter `name`, not percent-decoded; None when the
    /// route has none of that name.
    #[pyo3(signature = (name) -> "typing.Optional[str]")]
    fn path_param(&self, name: &str) -> Option<&str> {
        lookup(&self.view.params, name).first().copied()
    }

    /// Every value of the header `name`, in order, as earlier Middleware
    /// left them. Any case.
    #[pyo3(signature = (name) -> "list[str]")]
    fn header_values(&self, name: &str) -> Vec<&str> {
        header_values(&self.view.headers, name)
    }

    /// Every value of the query parameter `name`, percent-decoded, in order.
    #[pyo3(signature = (name) -> "list[str]")]
    fn query_values(&self, name: &str) -> Vec<&str> {
        lookup(&self.view.query, name)
    }

    /// The value of the cookie `name`, from the `Cookie` headers as earlier
    /// Middleware left them; None when it is not sent.
    #[pyo3(signature = (name) -> "typing.Optional[str]")]
    fn cookie(&self, name: &str) -> Option<&str> {
        header_values(&self.view.headers, "cookie")
            .into_iter()
            .flat_map(cookies)
            .find_map(|(n, value)| (n == name).then_some(value))
    }
}

/// The values of `name` among `pairs`, in order.
fn lookup<'a>(pairs: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    pairs
        .iter()
        .filter(|(n, _)| n == name)
        .map(|(_, v)| v.as_str())
        .collect()
}

/// The values of the header `name` among `headers`, whose names are
/// lowercase.
fn header_values<'a>(headers: &'a [(String, String)], name: &str) -> Vec<&'a str> {
    headers
        .iter()
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .collect()
}

/// A request once the gateway is done with it, for a `complete` hook.
#[pyclass(frozen, get_all, module = "_encore_runtime")]
pub struct GatewayCompleted {
    /// The status written to the client; 0 when none was.
    status: u16,
    /// The Middleware that answered it, or `"gateway"` when the gateway did.
    rejected_by: Option<String>,
    /// Why it failed, when it did.
    error: Option<String>,
    /// When it arrived, in nanoseconds since the Unix epoch.
    received_unix_nanos: i64,
    /// From its arrival until it was done, in nanoseconds.
    duration_nanos: u64,
    /// How long the service took, in nanoseconds, when it reached one.
    upstream_duration_nanos: Option<u64>,
    request_body_size: u64,
    response_body_size: u64,
}

impl GatewayCompleted {
    fn new(done: &Completed) -> Self {
        let received_unix_nanos = match done.received.duration_since(UNIX_EPOCH) {
            Ok(since) => nanos(since) as i64,
            Err(before) => -(nanos(before.duration()) as i64),
        };
        GatewayCompleted {
            status: done.status,
            rejected_by: done.rejected_by.clone(),
            error: done.error.clone(),
            received_unix_nanos,
            duration_nanos: nanos(done.duration),
            upstream_duration_nanos: done.upstream_duration.map(nanos),
            request_body_size: done.request_body_size,
            response_body_size: done.response_body_size,
        }
    }
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

/// A hook of a Middleware, for one request.
#[pyclass(frozen, module = "_encore_runtime")]
pub struct GatewayEvent {
    /// `"request"`, `"request_body"`, `"response"`, `"response_body"`,
    /// `"complete"`, or `"finish"`: the request's last event for the
    /// Middleware, after which it hears no more of it.
    kind: &'static str,
    /// The Middleware's id, as `gateway_register` returned it.
    middleware: u32,
    /// The request's id, unique among those in flight.
    request: u64,
    /// What an answer names; 0 when none is awaited, as for a `request`
    /// event the Middleware is told of for its later hooks.
    event_id: u64,
    /// The request: of a `request` or `complete` event.
    view: Option<Py<GatewayView>>,
    /// A body chunk, of a body event.
    chunk: Option<Py<PyBytes>>,
    /// Whether the chunk is the body's last.
    end: bool,
    /// The response's status, of a `response` event.
    status: Option<u16>,
    /// The response's headers, of a `response` event: read with
    /// `response_header_values`.
    headers: Vec<(String, String)>,
    /// What became of the request, of a `complete` event.
    completed: Option<Py<GatewayCompleted>>,
}

#[pymethods]
impl GatewayEvent {
    #[getter]
    fn kind(&self) -> &'static str {
        self.kind
    }

    #[getter]
    fn middleware(&self) -> u32 {
        self.middleware
    }

    #[getter]
    fn request(&self) -> u64 {
        self.request
    }

    #[getter]
    fn event_id(&self) -> u64 {
        self.event_id
    }

    #[getter]
    fn view(&self, py: Python<'_>) -> Option<Py<GatewayView>> {
        self.view.as_ref().map(|v| v.clone_ref(py))
    }

    #[getter]
    fn chunk(&self, py: Python<'_>) -> Option<Py<PyBytes>> {
        self.chunk.as_ref().map(|c| c.clone_ref(py))
    }

    #[getter]
    fn end(&self) -> bool {
        self.end
    }

    #[getter]
    fn status(&self) -> Option<u16> {
        self.status
    }

    #[getter]
    fn completed(&self, py: Python<'_>) -> Option<Py<GatewayCompleted>> {
        self.completed.as_ref().map(|c| c.clone_ref(py))
    }

    /// Every value of the response header `name`, of a `response` event, in
    /// order, as later Middleware left them. Any case.
    #[pyo3(signature = (name) -> "list[str]")]
    fn response_header_values(&self, name: &str) -> Vec<&str> {
        header_values(&self.headers, name)
    }
}

impl GatewayEvent {
    fn new(py: Python<'_>, event: Event) -> PyResult<Self> {
        let mut out = GatewayEvent {
            kind: "finish",
            middleware: event.middleware,
            request: event.request,
            event_id: event.event_id,
            view: None,
            chunk: None,
            end: false,
            status: None,
            headers: Vec::new(),
            completed: None,
        };
        match event.payload {
            Payload::Request(view) => {
                out.kind = "request";
                out.view = Some(Py::new(py, GatewayView { view: *view })?);
            }
            Payload::RequestBody { chunk, end } => {
                out.kind = "request_body";
                out.chunk = Some(PyBytes::new(py, &chunk).unbind());
                out.end = end;
            }
            Payload::ResponseBody { chunk, end } => {
                out.kind = "response_body";
                out.chunk = Some(PyBytes::new(py, &chunk).unbind());
                out.end = end;
            }
            Payload::Response { status, headers } => {
                out.kind = "response";
                out.status = Some(status);
                out.headers = headers;
            }
            Payload::Complete(done) => {
                out.kind = "complete";
                out.completed = Some(Py::new(py, GatewayCompleted::new(&done))?);
                out.view = Some(Py::new(py, GatewayView { view: done.request })?);
            }
            Payload::Finish => {}
        }
        Ok(out)
    }
}

/// Registers a Middleware, as its JSON spec states it, after those registered
/// before, and returns its id, which its events name. Names and interests
/// are checked when the gateway is served.
#[pyfunction]
#[pyo3(signature = (spec_json) -> "int")]
pub fn gateway_register(spec_json: &str) -> PyResult<u32> {
    host().register(spec_json).map_err(to_pyerr)
}

/// Serves the gateway the runtime config hosts, where the environment says,
/// with the Middleware registered, until the runtime's shutdown stops it.
/// Returns once it is listening, with where.
#[pyfunction]
#[pyo3(signature = (runtime) -> "str")]
pub fn gateway_serve(py: Python<'_>, runtime: PyRef<'_, Runtime>) -> PyResult<String> {
    let core = runtime.core().clone();
    py.detach(|| {
        let env = ProgramEnv::from_env().map_err(|err| err.to_string())?;
        host()
            .serve(
                core.config_proto(),
                &env,
                core.tokio_handle(),
                core.resources().serving(),
            )
            .map(|listen| listen.to_string())
            .map_err(|err| err.to_string())
    })
    .map_err(to_pyerr)
}

/// Waits up to `timeout` seconds for hook events, and takes up to `max` of
/// them, in the order they were queued: an empty list when none came in
/// time, and None once the gateway has stopped and every event was taken.
/// The wait releases the GIL.
#[pyfunction]
#[pyo3(signature = (max, timeout) -> "list[GatewayEvent] | None")]
pub fn gateway_next(
    py: Python<'_>,
    max: usize,
    timeout: f64,
) -> PyResult<Option<Vec<GatewayEvent>>> {
    let timeout = Duration::try_from_secs_f64(timeout)
        .map_err(|err| PyValueError::new_err(format!("timeout: {err}")))?;
    match py.detach(|| host().next_events(max, timeout)) {
        Events::Batch { events, .. } => events
            .into_iter()
            .map(|event| GatewayEvent::new(py, event))
            .collect::<PyResult<Vec<_>>>()
            .map(Some),
        Events::Timeout => Ok(Some(Vec::new())),
        Events::Closed => Ok(None),
    }
}

/// Lets the request of the `request` event `event_id` through, with
/// `header_edits` (op 0 set, 1 add, 2 remove; name; value), Request Context
/// fields in `context` set (name, encoded value) or unset (name, None), in
/// order, `attributes` for its edge span (str, bool, int or float values),
/// and the Middleware's later hooks in `skip` (2 request body, 4 response, 8
/// response body, 16 complete) skipped. False when no hook waits for it any
/// more.
#[pyfunction]
#[pyo3(signature = (event_id, header_edits, context, attributes, skip) -> "bool")]
pub fn gateway_continue(
    event_id: u64,
    header_edits: Vec<(u8, String, String)>,
    context: Vec<(String, Option<String>)>,
    attributes: Vec<(String, Bound<'_, PyAny>)>,
    skip: u8,
) -> PyResult<bool> {
    let decision = Decision::Continue(Continue {
        header_edits: edits(header_edits)?,
        context,
        attributes: attributes
            .into_iter()
            .map(|(key, value)| Ok((key, attribute(&value)?)))
            .collect::<PyResult<_>>()?,
        skip: hooks(skip),
    });
    host()
        .answer_request(event_id, Reply::Ok(decision))
        .map_err(to_pyerr)
}

/// Answers the request of the `request` event `event_id` itself, with
/// `status`: an Encore error when `code` is given, with `message`, else
/// `body` as it is. False when no hook waits for it any more.
#[pyfunction]
#[pyo3(signature = (event_id, status, code, message, headers, body) -> "bool")]
pub fn gateway_respond(
    event_id: u64,
    status: u16,
    code: Option<String>,
    message: String,
    headers: Vec<(String, String)>,
    body: Option<Vec<u8>>,
) -> PyResult<bool> {
    let rejection = Rejection {
        status,
        code,
        message,
        headers,
        body: body.map(Into::into),
    };
    host()
        .answer_request(event_id, Reply::Ok(Decision::Respond(rejection)))
        .map_err(to_pyerr)
}

/// Answers the `response` event `event_id` with `header_edits` to the
/// response, as `gateway_continue` takes them. False when no hook waits for
/// it any more.
#[pyfunction]
#[pyo3(signature = (event_id, header_edits) -> "bool")]
pub fn gateway_response_edits(
    event_id: u64,
    header_edits: Vec<(u8, String, String)>,
) -> PyResult<bool> {
    host()
        .answer_response(event_id, Reply::Ok(edits(header_edits)?))
        .map_err(to_pyerr)
}

/// Fails the hook of the event `event_id`, a `"request"` or `"response"`
/// event as `hook` says, with `message`, `how` it failed: `"error"`, an
/// error it raised; `"panic"`, one it did not mean to; `"timeout"`, it ran
/// out of time, which a fail-closed Middleware answers with 503 as it does
/// the gateway's own timeout. The Middleware's `onError` decides what
/// becomes of the request. False when no hook waits for it any more.
#[pyfunction]
#[pyo3(signature = (event_id, hook, message, how) -> "bool")]
pub fn gateway_fail(event_id: u64, hook: &str, message: String, how: &str) -> PyResult<bool> {
    fn failed<T>(message: String, how: &str) -> PyResult<Reply<T>> {
        match how {
            "error" => Ok(Reply::Error(message)),
            "panic" => Ok(Reply::Panic(message)),
            "timeout" => Ok(Reply::Timeout(message)),
            other => Err(PyValueError::new_err(format!(
                "unknown hook failure mode {other:?}"
            ))),
        }
    }
    match hook {
        "request" => host().answer_request(event_id, failed(message, how)?),
        "response" => host().answer_response(event_id, failed(message, how)?),
        other => {
            return Err(PyValueError::new_err(format!(
                "unknown hook kind {other:?}"
            )));
        }
    }
    .map_err(to_pyerr)
}

/// How long, in seconds, the hook of the `request` or `response` event
/// `event_id` has waited for its answer; None once it waits no more, as when
/// its Middleware's timeout passed and the gateway went on without it. The
/// dispatcher runs a hook only while it is waited for, and for what is left
/// of its timeout.
#[pyfunction]
#[pyo3(signature = (event_id) -> "typing.Optional[float]")]
pub fn gateway_waited(event_id: u64) -> Option<f64> {
    host().waited(event_id).map(|d| d.as_secs_f64())
}

/// How many body chunks and `complete` events were dropped, Python not
/// keeping up.
#[pyfunction]
#[pyo3(signature = () -> "int")]
pub fn gateway_dropped() -> u64 {
    host().dropped()
}

fn edits(edits: Vec<(u8, String, String)>) -> PyResult<Vec<HeaderEdit>> {
    edits
        .into_iter()
        .map(|(op, name, value)| match op {
            0 => Ok(HeaderEdit::Set { name, value }),
            1 => Ok(HeaderEdit::Add { name, value }),
            2 => Ok(HeaderEdit::Remove { name }),
            other => Err(PyValueError::new_err(format!(
                "unknown header edit {other}"
            ))),
        })
        .collect()
}

fn attribute(value: &Bound<'_, PyAny>) -> PyResult<AttributeValue> {
    // A bool is an int to Python: checked first.
    if value.is_instance_of::<PyBool>() {
        Ok(AttributeValue::Bool(value.extract()?))
    } else if value.is_instance_of::<PyInt>() {
        Ok(AttributeValue::Int(value.extract()?))
    } else if value.is_instance_of::<PyFloat>() {
        Ok(AttributeValue::Float(value.extract()?))
    } else if value.is_instance_of::<PyString>() {
        Ok(AttributeValue::String(value.extract()?))
    } else {
        Err(PyTypeError::new_err(format!(
            "a span attribute is a str, bool, int or float, not {}",
            value.get_type().name()?
        )))
    }
}

/// The hooks of the bits in `bits`, as the host numbers them.
fn hooks(bits: u8) -> Hooks {
    [
        Hooks::REQUEST,
        Hooks::REQUEST_BODY,
        Hooks::RESPONSE,
        Hooks::RESPONSE_BODY,
        Hooks::COMPLETE,
    ]
    .into_iter()
    .enumerate()
    .filter(|(bit, _)| bits & (1 << bit) != 0)
    .fold(Hooks::NONE, |set, (_, hook)| set | hook)
}
