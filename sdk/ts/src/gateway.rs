//! Gateway Middleware, for a gateway program: the binding of the SDK core's
//! gateway variant (`encore_sdk_core_gateway::host`), which
//! `@encore.dev/sdk/gateway` drives. Built with the `gateway` feature, into
//! the runtime's gateway variant, `encore-runtime-gateway.node`, which the
//! loader loads for a gateway program.
//!
//! The host queues each hook a Middleware takes as an event. A thread of the
//! binding's own pulls them and hands each batch to JavaScript on its event
//! loop ([`gateway_serve`]), as objects of their own; JavaScript answers the
//! `request` and `response` events that await an answer
//! ([`gateway_continue`], [`gateway_respond`], [`gateway_response_edits`],
//! [`gateway_fail`]). The hand-off holds at most a few batches, so a loop that
//! falls behind leaves the events in the host's queue, whose bounds apply.

use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

use encore_gateway::middleware::{
    AttributeValue, Completed, Continue, Decision, HeaderEdit, Hooks, Rejection, RequestView,
    cookies,
};
use encore_gateway::program::ProgramEnv;
use encore_sdk_core_gateway::host::{Events, Host};
use encore_sdk_core_gateway::packed::{Event, Payload, Reply};
use napi::bindgen_prelude::{Buffer, Either3};
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{Env, Error, JsFunction, JsObject, JsUnknown, Status};
use napi_derive::napi;

use crate::runtime::Runtime;

/// How many events one pull takes at most, and how long it waits for one.
const PULL_MAX: usize = 64;
const PULL_TIMEOUT: Duration = Duration::from_secs(1);

/// How many batches wait for the event loop at most. Past it the puller
/// waits, and the events stay in the host's bounded queue.
const BATCHES_QUEUED: usize = 4;

/// The process's gateway program.
fn host() -> &'static Host {
    static HOST: OnceLock<Host> = OnceLock::new();
    HOST.get_or_init(Host::new)
}

fn failure(err: impl std::fmt::Display) -> Error {
    Error::new(Status::GenericFailure, err.to_string())
}

/// A request, as a Middleware is shown it: all of its headers, query
/// parameters and cookies, kept in Rust and handed to JavaScript only as a
/// hook reads them, so what a hook does not read costs it nothing.
#[napi]
pub struct GatewayView {
    view: RequestView,
}

#[napi]
impl GatewayView {
    /// The gateway serving it.
    #[napi(getter)]
    pub fn gateway(&self) -> String {
        self.view.gateway.clone()
    }

    /// The service it is routed to.
    #[napi(getter)]
    pub fn service(&self) -> String {
        self.view.service.clone()
    }

    /// The template of the route it matched.
    #[napi(getter)]
    pub fn route(&self) -> String {
        self.view.route.clone()
    }

    #[napi(getter)]
    pub fn method(&self) -> String {
        self.view.method.clone()
    }

    /// As it arrived: not percent-decoded.
    #[napi(getter)]
    pub fn path(&self) -> String {
        self.view.path.clone()
    }

    #[napi(getter)]
    pub fn host(&self) -> Option<String> {
        self.view.host.clone()
    }

    #[napi(getter)]
    pub fn client_ip(&self) -> Option<String> {
        self.view.client_ip.map(|ip| ip.to_string())
    }

    #[napi(getter)]
    pub fn traceparent(&self) -> Option<String> {
        self.view.trace.as_ref().map(|t| t.traceparent.clone())
    }

    #[napi(getter)]
    pub fn tracestate(&self) -> Option<String> {
        self.view.trace.as_ref().and_then(|t| t.tracestate.clone())
    }

    /// The Request Context fields earlier Middleware set, each encoded as on
    /// the wire: base64url of its JSON. For a `complete` event, those the
    /// request was forwarded with.
    #[napi(getter)]
    pub fn context(&self) -> Vec<GatewayField> {
        self.view
            .context
            .iter()
            .map(|(name, value)| GatewayField {
                name: name.clone(),
                value: Some(value.clone()),
            })
            .collect()
    }

    /// The route's path parameter `name`, not percent-decoded; undefined when
    /// the route has none of that name.
    #[napi]
    pub fn path_param(&self, name: String) -> Option<String> {
        lookup(&self.view.params, &name)
            .first()
            .map(|v| v.to_string())
    }

    /// Every value of the header `name`, in order, as earlier Middleware
    /// left them. Any case.
    #[napi]
    pub fn header_values(&self, name: String) -> Vec<String> {
        owned(header_values(&self.view.headers, &name))
    }

    /// Every value of the query parameter `name`, percent-decoded, in order.
    #[napi]
    pub fn query_values(&self, name: String) -> Vec<String> {
        owned(lookup(&self.view.query, &name))
    }

    /// The value of the cookie `name`, from the `Cookie` headers as earlier
    /// Middleware left them; undefined when it is not sent.
    #[napi]
    pub fn cookie(&self, name: String) -> Option<String> {
        header_values(&self.view.headers, "cookie")
            .into_iter()
            .flat_map(cookies)
            .find_map(|(n, value)| (n == name).then(|| value.to_string()))
    }
}

/// A response's headers, of a `response` event, kept in Rust as a view's
/// are.
#[napi]
pub struct GatewayHeaders {
    headers: Vec<(String, String)>,
}

#[napi]
impl GatewayHeaders {
    /// Every value of the header `name`, in order, as later Middleware left
    /// them. Any case.
    #[napi]
    pub fn values(&self, name: String) -> Vec<String> {
        owned(header_values(&self.headers, &name))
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

fn owned(values: Vec<&str>) -> Vec<String> {
    values.into_iter().map(str::to_string).collect()
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// `done`, as a `complete` event's `completed`: times in milliseconds,
/// `receivedUnixMs` since the Unix epoch.
fn completed(env: &Env, done: &Completed) -> napi::Result<JsObject> {
    let received = match done.received.duration_since(UNIX_EPOCH) {
        Ok(since) => millis(since),
        Err(before) => -millis(before.duration()),
    };
    let mut obj = env.create_object()?;
    obj.set_named_property("status", done.status as u32)?;
    obj.set_named_property("rejectedBy", done.rejected_by.clone())?;
    obj.set_named_property("error", done.error.clone())?;
    obj.set_named_property("receivedUnixMs", received)?;
    obj.set_named_property("durationMs", millis(done.duration))?;
    obj.set_named_property("upstreamDurationMs", done.upstream_duration.map(millis))?;
    obj.set_named_property("requestBodySize", done.request_body_size as f64)?;
    obj.set_named_property("responseBodySize", done.response_body_size as f64)?;
    Ok(obj)
}

/// `event`, as JavaScript is handed it. Ids are numbers: the host counts
/// them up from 1, far below where a double stops being exact.
///
/// `kind` is `"request"`, `"requestBody"`, `"response"`, `"responseBody"`,
/// `"complete"`, or `"finish"`: the request's last event for the Middleware,
/// after which it hears no more of it. `eventId` is what an answer names; 0
/// when none is awaited, as for a `request` event the Middleware is told of
/// for its later hooks.
fn event_object(env: &Env, event: Event) -> napi::Result<JsObject> {
    let mut obj = env.create_object()?;
    obj.set_named_property("middleware", event.middleware)?;
    obj.set_named_property("request", event.request as f64)?;
    obj.set_named_property("eventId", event.event_id as f64)?;
    let kind = match event.payload {
        Payload::Request(view) => {
            let view = GatewayView { view: *view }.into_instance(*env)?;
            obj.set_named_property("view", view.as_object(*env))?;
            "request"
        }
        Payload::RequestBody { chunk, end } => {
            obj.set_named_property(
                "chunk",
                env.create_buffer_with_data(chunk.to_vec())?.into_raw(),
            )?;
            obj.set_named_property("end", end)?;
            "requestBody"
        }
        Payload::ResponseBody { chunk, end } => {
            obj.set_named_property(
                "chunk",
                env.create_buffer_with_data(chunk.to_vec())?.into_raw(),
            )?;
            obj.set_named_property("end", end)?;
            "responseBody"
        }
        Payload::Response { status, headers } => {
            obj.set_named_property("status", status as u32)?;
            let headers = GatewayHeaders { headers }.into_instance(*env)?;
            obj.set_named_property("headers", headers.as_object(*env))?;
            "response"
        }
        Payload::Complete(done) => {
            obj.set_named_property("completed", completed(env, &done)?)?;
            let view = GatewayView { view: done.request }.into_instance(*env)?;
            obj.set_named_property("view", view.as_object(*env))?;
            "complete"
        }
        Payload::Finish => "finish",
    };
    obj.set_named_property("kind", kind)?;
    Ok(obj)
}

/// A batch, or null once the gateway has stopped and every event was handed
/// on.
fn batch_arg(ctx: ThreadSafeCallContext<Option<Vec<Event>>>) -> napi::Result<Vec<JsUnknown>> {
    let env = ctx.env;
    let arg = match ctx.value {
        None => env.get_null()?.into_unknown(),
        Some(events) => {
            let mut arr = env.create_array_with_length(events.len())?;
            for (i, event) in events.into_iter().enumerate() {
                arr.set_element(i as u32, event_object(&env, event)?)?;
            }
            arr.into_unknown()
        }
    };
    Ok(vec![arg])
}

/// Registers a Middleware, as its JSON spec states it, after those registered
/// before, and returns its id, which its events name. Names and interests
/// are checked when the gateway is served.
#[napi]
pub fn gateway_register(spec_json: String) -> napi::Result<u32> {
    host().register(&spec_json).map_err(failure)
}

/// Serves the gateway the runtime config hosts, where the environment says,
/// with the Middleware registered, until the runtime's shutdown stops it.
/// Returns once it is listening, with where.
///
/// Each batch of hook events is handed to `onEvents` on the event loop, in
/// the order the host queued them, and null once the gateway has stopped
/// and every event was handed on. Until then the event loop is kept alive.
#[napi(ts_args_type = "runtime: Runtime, onEvents: (events: Array<object> | null) => void")]
pub fn gateway_serve(runtime: &Runtime, on_events: JsFunction) -> napi::Result<String> {
    let tsfn: ThreadsafeFunction<Option<Vec<Event>>, ErrorStrategy::Fatal> =
        on_events.create_threadsafe_function(BATCHES_QUEUED, batch_arg)?;
    let core = runtime.runtime.clone();
    let env_vars = ProgramEnv::from_env().map_err(failure)?;
    let listen = host()
        .serve(
            core.config_proto(),
            &env_vars,
            core.tokio_handle(),
            core.resources().serving(),
        )
        .map_err(failure)?;
    std::thread::Builder::new()
        .name("encore-gateway".into())
        .spawn(move || pull(tsfn))
        .map_err(failure)?;
    Ok(listen.to_string())
}

/// Hands the host's batches to the event loop until the gateway stops.
fn pull(tsfn: ThreadsafeFunction<Option<Vec<Event>>, ErrorStrategy::Fatal>) {
    loop {
        let batch = match host().next_events(PULL_MAX, PULL_TIMEOUT) {
            Events::Batch { events, .. } => Some(events),
            Events::Timeout => continue,
            Events::Closed => None,
        };
        let last = batch.is_none();
        let status = tsfn.call(batch, ThreadsafeFunctionCallMode::Blocking);
        if last || status != Status::Ok {
            // Closing: the event loop is gone. Dropping the function lets it
            // end otherwise.
            return;
        }
    }
}

/// An edit to a request's or response's headers: `op` 0 sets, 1 adds, 2
/// removes the header.
#[napi(object)]
pub struct GatewayHeaderEdit {
    pub op: u32,
    pub name: String,
    pub value: String,
}

/// An attribute of a request's edge span: an integer when `integer` is set
/// and `value` a number.
#[napi(object)]
pub struct GatewayAttribute {
    pub key: String,
    pub value: Either3<String, bool, f64>,
    pub integer: Option<bool>,
}

/// A Request Context field, encoded as on the wire. A null `value` clears
/// it, in what a hook answers.
#[napi(object)]
pub struct GatewayField {
    pub name: String,
    pub value: Option<String>,
}

/// A header of a response a Middleware answers with.
#[napi(object)]
pub struct GatewayHeader {
    pub name: String,
    pub value: String,
}

/// Lets the request of the `request` event `eventId` through, with
/// `headerEdits`, the Request Context fields in `context` set (or cleared,
/// with a null value), `attributes` for its edge span, and the Middleware's
/// later hooks in `skip` (2 request body, 4 response, 8 response body, 16
/// complete) skipped. False when no hook waits for it any more.
#[napi]
pub fn gateway_continue(
    event_id: f64,
    header_edits: Vec<GatewayHeaderEdit>,
    context: Vec<GatewayField>,
    attributes: Vec<GatewayAttribute>,
    skip: u32,
) -> napi::Result<bool> {
    let decision = Decision::Continue(Continue {
        header_edits: edits(header_edits)?,
        context: context.into_iter().map(|f| (f.name, f.value)).collect(),
        attributes: attributes
            .into_iter()
            .map(|a| (a.key, attribute(a.value, a.integer.unwrap_or(false))))
            .collect(),
        skip: hooks(skip),
    });
    host()
        .answer_request(event_id as u64, Reply::Ok(decision))
        .map_err(failure)
}

/// Answers the request of the `request` event `eventId` itself, with
/// `status`: an Encore error when `code` is given, with `message`, else
/// `body` as it is. False when no hook waits for it any more.
#[napi]
pub fn gateway_respond(
    event_id: f64,
    status: u32,
    code: Option<String>,
    message: String,
    headers: Vec<GatewayHeader>,
    body: Option<Buffer>,
) -> napi::Result<bool> {
    let status =
        u16::try_from(status).map_err(|_| failure(format!("invalid HTTP status code {status}")))?;
    let rejection = Rejection {
        status,
        code,
        message,
        headers: headers.into_iter().map(|h| (h.name, h.value)).collect(),
        body: body.map(|b| bytes::Bytes::copy_from_slice(&b)),
    };
    host()
        .answer_request(event_id as u64, Reply::Ok(Decision::Respond(rejection)))
        .map_err(failure)
}

/// Answers the `response` event `eventId` with `headerEdits` to the
/// response. False when no hook waits for it any more.
#[napi]
pub fn gateway_response_edits(
    event_id: f64,
    header_edits: Vec<GatewayHeaderEdit>,
) -> napi::Result<bool> {
    host()
        .answer_response(event_id as u64, Reply::Ok(edits(header_edits)?))
        .map_err(failure)
}

/// Fails the hook of the event `eventId`, a `"request"` or `"response"`
/// event as `hook` says, with `message`, `how` it failed: `"error"`, an
/// error it threw; `"panic"`, one it did not mean to; `"timeout"`, it ran
/// out of time, which a fail-closed Middleware answers with 503 as it does
/// the gateway's own timeout. The Middleware's `onError` decides what
/// becomes of the request. False when no hook waits for it any more.
#[napi]
pub fn gateway_fail(
    event_id: f64,
    hook: String,
    message: String,
    how: String,
) -> napi::Result<bool> {
    fn failed<T>(message: String, how: &str) -> napi::Result<Reply<T>> {
        match how {
            "error" => Ok(Reply::Error(message)),
            "panic" => Ok(Reply::Panic(message)),
            "timeout" => Ok(Reply::Timeout(message)),
            other => Err(failure(format!("unknown hook failure mode {other:?}"))),
        }
    }
    let id = event_id as u64;
    match hook.as_str() {
        "request" => host().answer_request(id, failed(message, &how)?),
        "response" => host().answer_response(id, failed(message, &how)?),
        other => return Err(failure(format!("unknown hook type {other:?}"))),
    }
    .map_err(failure)
}

/// How long, in milliseconds, the hook of the `request` or `response` event
/// `eventId` has waited for its answer; null once it waits no more, as when
/// its Middleware's timeout passed and the gateway went on without it. The
/// dispatcher runs a hook only while it is waited for, and for what is left
/// of its timeout.
#[napi]
pub fn gateway_waited(event_id: f64) -> Option<f64> {
    host().waited(event_id as u64).map(millis)
}

/// How many body chunks and `complete` events were dropped, JavaScript not
/// keeping up.
#[napi]
pub fn gateway_dropped() -> f64 {
    host().dropped() as f64
}

fn edits(edits: Vec<GatewayHeaderEdit>) -> napi::Result<Vec<HeaderEdit>> {
    edits
        .into_iter()
        .map(|GatewayHeaderEdit { op, name, value }| match op {
            0 => Ok(HeaderEdit::Set { name, value }),
            1 => Ok(HeaderEdit::Add { name, value }),
            2 => Ok(HeaderEdit::Remove { name }),
            other => Err(failure(format!("unknown header edit {other}"))),
        })
        .collect()
}

fn attribute(value: Either3<String, bool, f64>, integer: bool) -> AttributeValue {
    match value {
        Either3::A(s) => AttributeValue::String(s),
        Either3::B(b) => AttributeValue::Bool(b),
        Either3::C(n) if integer => AttributeValue::Int(n as i64),
        Either3::C(n) => AttributeValue::Float(n),
    }
}

/// The hooks of the bits in `bits`, as the host numbers them.
fn hooks(bits: u32) -> Hooks {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_bits_name_the_hooks_as_the_host_numbers_them() {
        assert!(hooks(0) == Hooks::NONE);
        assert!(hooks(4 | 16) == Hooks::RESPONSE | Hooks::COMPLETE);
        assert!(hooks(2 | 8) == Hooks::REQUEST_BODY | Hooks::RESPONSE_BODY);
    }

    #[test]
    fn a_number_is_an_integer_attribute_only_when_said_to_be() {
        assert_eq!(attribute(Either3::C(3.0), true), AttributeValue::Int(3));
        assert_eq!(
            attribute(Either3::C(3.5), false),
            AttributeValue::Float(3.5)
        );
        assert_eq!(
            attribute(Either3::A("u1".into()), false),
            AttributeValue::String("u1".into())
        );
    }

    #[test]
    fn header_values_are_found_in_any_case() {
        let headers = vec![
            ("x-tenant".to_string(), "a".to_string()),
            ("x-tenant".to_string(), "b".to_string()),
        ];
        assert_eq!(header_values(&headers, "X-Tenant"), ["a", "b"]);
        assert!(header_values(&headers, "x-other").is_empty());
    }

    #[test]
    fn an_unknown_header_edit_is_refused() {
        let edit = |op| GatewayHeaderEdit {
            op,
            name: "x".into(),
            value: "v".into(),
        };
        assert!(edits(vec![edit(0), edit(1), edit(2)]).is_ok());
        assert!(edits(vec![edit(3)]).is_err());
    }
}
