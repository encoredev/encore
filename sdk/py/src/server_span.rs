//! The span `encore.server.run` records for each request, in Rust: started
//! when the request arrives, continuing the trace it came with, and ended
//! with the response, with the attributes of OpenTelemetry's stable HTTP
//! semantic conventions that Encore's trace and metrics views read. Python
//! only supplies the result of handling the request; code that
//! changes the request's span (`trace.get_current_span()`) does so here.

use std::net::SocketAddr;
use std::time::SystemTime;

use encore_sdk_core::telemetry::opentelemetry::trace::{
    Span as _, SpanKind, Status, TraceContextExt, Tracer as _,
};
use encore_sdk_core::telemetry::opentelemetry::{Array, Context, KeyValue, StringValue, Value};
use encore_sdk_core::telemetry::{Span, SpanContext, SpanContextExt, Tracer};
use http::header::HOST;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyFloat, PyInt, PyList, PyString, PyTuple};

/// The instrumentation scope of the request spans.
pub const SCOPE: &str = encore_sdk_core::telemetry::scope::SDK;

/// Starts the `SERVER` span of the request `parts`, from `arrival`, as the
/// child of the span its `traceparent` names, if any.
pub fn start(
    tracer: &Tracer,
    redactor: &encore_sdk_core::redaction::Redactor,
    parts: &http::request::Parts,
    peer: SocketAddr,
    arrival: SystemTime,
    version: &'static str,
) -> Span {
    let parent = parent_context(&parts.headers);
    // A valid parent decides sampling for its children. Start the child
    // for propagation, but skip route matching, redaction and attributes
    // when the parent has already decided against recording.
    let remote = parent.span();
    if remote.span_context().is_valid() && !remote.span_context().is_sampled() {
        return tracer
            .span_builder("HTTP")
            .with_kind(SpanKind::Server)
            .with_start_time(arrival)
            .start_with_context(tracer, &parent);
    }

    let method = parts.method.as_str();
    let method_attr = method_attribute(method);
    let mut attrs = Vec::with_capacity(10);
    attrs.push(KeyValue::new("http.request.method", method_attr.to_owned()));
    if method_attr == "_OTHER" {
        attrs.push(KeyValue::new(
            "http.request.method_original",
            method.to_string(),
        ));
    }
    let mut route = None;
    if let Some(target) = parts.uri.path_and_query() {
        let http = redactor.http(&parts.method, target);
        let url = http.request_url();
        route = url.route.filter(|route| valid_route(route));
        if let Some(route) = route.as_ref() {
            attrs.push(KeyValue::new("http.route", route.clone()));
        }
        if let Some(path) = url.path {
            attrs.push(KeyValue::new("url.path", path));
        }
        if let Some(query) = url.query.filter(|q| !q.is_empty()) {
            attrs.push(KeyValue::new("url.query", query));
        }
        if let Some(agent) = http.request_user_agent(&parts.headers) {
            attrs.push(KeyValue::new("user_agent.original", agent));
        }
    }
    attrs.push(KeyValue::new("url.scheme", "http"));
    attrs.push(KeyValue::new("network.protocol.version", version));
    let host = parts
        .headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .or_else(|| parts.uri.authority().map(|a| a.as_str()));
    if let Some(host) = host {
        let (address, port) = split_host(host);
        attrs.push(KeyValue::new("server.address", address.to_string()));
        if let Some(port) = port {
            attrs.push(KeyValue::new("server.port", i64::from(port)));
        }
    }
    attrs.push(KeyValue::new("client.address", peer.ip().to_string()));
    let name = span_name(method_attr, route.as_deref());
    tracer
        .span_builder(name)
        .with_kind(SpanKind::Server)
        .with_attributes(attrs)
        .with_start_time(arrival)
        .start_with_context(tracer, &parent)
}

/// A standard request method or `_OTHER` for the semantic attribute.
fn method_attribute(method: &str) -> &str {
    match method {
        "CONNECT" | "DELETE" | "GET" | "HEAD" | "OPTIONS" | "PATCH" | "POST" | "PUT" | "TRACE"
        | "QUERY" => method,
        _ => "_OTHER",
    }
}

/// Whether a deployed template is application-relative and contains no query or fragment.
fn valid_route(route: &str) -> bool {
    route.starts_with('/')
        && !route.starts_with("//")
        && !route.contains(['?', '#'])
        && !route.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// The exported span name for a request and its selected route.
fn span_name(method: &str, route: Option<&str>) -> String {
    let method = match method {
        "_OTHER" => "HTTP",
        method => method,
    };
    match route {
        Some(route) => format!("{method} {route}"),
        None => method.to_owned(),
    }
}

/// The remote span a request's W3C trace context names, if valid.
fn parent_context(headers: &http::HeaderMap) -> Context {
    let traceparent = headers.get("traceparent").and_then(|v| v.to_str().ok());
    let tracestate = headers.get("tracestate").and_then(|v| v.to_str().ok());
    match traceparent.and_then(|tp| SpanContext::parse_traceparent(tp, tracestate)) {
        Some(ctx) => Context::new().with_remote_span_context(ctx),
        None => Context::new(),
    }
}

/// A `Host` header's address and port.
fn split_host(host: &str) -> (&str, Option<u16>) {
    if let Some(rest) = host.strip_prefix('[') {
        let (address, after) = rest.split_once(']').unwrap_or((rest, ""));
        return (
            address,
            after.strip_prefix(':').and_then(|p| p.parse().ok()),
        );
    }
    match host.rsplit_once(':') {
        Some((address, port)) => match port.parse() {
            Ok(port) => (address, Some(port)),
            Err(_) => (host, None),
        },
        None => (host, None),
    }
}

/// What the app raised.
pub struct Exception {
    pub type_name: String,
    pub message: String,
    pub stacktrace: String,
}

/// End the span with the response status and any exception.
pub fn finish(mut span: Span, status: Option<u16>, exception: Option<Exception>) {
    if !span.is_recording() {
        return;
    }
    let mut status = status;
    if let Some(e) = exception {
        span.add_event(
            "exception",
            vec![
                KeyValue::new("exception.type", e.type_name.clone()),
                KeyValue::new("exception.message", e.message.clone()),
                KeyValue::new("exception.stacktrace", e.stacktrace),
            ],
        );
        span.set_attribute(KeyValue::new("error.type", e.type_name));
        span.set_status(Status::error(e.message));
        // The server answers an exception with a 500 the app never sends.
        status.get_or_insert(500);
    } else if let Some(code) = status.filter(|code| *code >= 500) {
        span.set_attribute(KeyValue::new("error.type", code.to_string()));
        span.set_status(Status::error(""));
    }
    if let Some(code) = status {
        span.set_attribute(KeyValue::new("http.response.status_code", i64::from(code)));
    }
    span.end();
}

/// A Python attribute value as an OpenTelemetry one: a `bool`, `int`,
/// `float` or `str`, or a list or tuple of one of them. `None` for anything
/// else, which OpenTelemetry does not record.
pub fn attribute_value(value: &Bound<'_, PyAny>) -> Option<Value> {
    if value.is_instance_of::<PyBool>() {
        return value.extract::<bool>().ok().map(Value::Bool);
    }
    if value.is_instance_of::<PyInt>() {
        return value.extract::<i64>().ok().map(Value::I64);
    }
    if value.is_instance_of::<PyFloat>() {
        return value.extract::<f64>().ok().map(Value::F64);
    }
    if value.is_instance_of::<PyString>() {
        return value
            .extract::<String>()
            .ok()
            .map(|s| Value::String(s.into()));
    }
    if !(value.is_instance_of::<PyList>() || value.is_instance_of::<PyTuple>()) {
        return None;
    }
    let items: Vec<Value> = value
        .try_iter()
        .ok()?
        .map(|item| item.ok().and_then(|item| attribute_value(&item)))
        .collect::<Option<_>>()?;
    let array = match items.first() {
        None | Some(Value::String(_)) => Array::String(
            items
                .into_iter()
                .map(|v| match v {
                    Value::String(s) => Some(s),
                    _ => None,
                })
                .collect::<Option<Vec<StringValue>>>()?,
        ),
        Some(Value::Bool(_)) => Array::Bool(
            items
                .into_iter()
                .map(|v| match v {
                    Value::Bool(b) => Some(b),
                    _ => None,
                })
                .collect::<Option<_>>()?,
        ),
        Some(Value::I64(_)) => Array::I64(
            items
                .into_iter()
                .map(|v| match v {
                    Value::I64(i) => Some(i),
                    _ => None,
                })
                .collect::<Option<_>>()?,
        ),
        Some(Value::F64(_)) => Array::F64(
            items
                .into_iter()
                .map(|v| match v {
                    Value::F64(f) => Some(f),
                    _ => None,
                })
                .collect::<Option<_>>()?,
        ),
        Some(_) => return None,
    };
    Some(Value::Array(array))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsampled_requests_still_propagate_their_context() {
        let tracer = encore_sdk_core::telemetry::Pipeline::unexported(1.0).tracer();
        let redactor =
            encore_sdk_core::redaction::Redactor::from_runtime_config(&Default::default());
        let (parts, _) = http::Request::builder()
            .uri("/items/42?token=private")
            .header(
                "traceparent",
                "00-0123456789abcdef0123456789abcdef-0123456789abcdef-00",
            )
            .header("tracestate", "vendor=abc")
            .body(())
            .unwrap()
            .into_parts();
        let ctx = parent_context(&parts.headers);
        let parent = ctx.span();
        let parent = parent.span_context();
        let span = start(
            &tracer,
            &redactor,
            &parts,
            "127.0.0.1:1234".parse().unwrap(),
            SystemTime::now(),
            "1.1",
        );
        assert!(!span.is_recording());
        assert_eq!(span.parent_span_id(), Some(parent.span_id()));
        let child = span.span_context();
        assert!(child.is_valid());
        assert_ne!(child.span_id(), parent.span_id());
        assert_eq!(child.trace_id(), parent.trace_id());
        assert_eq!(child.trace_state().header(), "vendor=abc");
    }

    #[test]
    fn hosts_split_into_address_and_port() {
        assert_eq!(split_host("example.com:8080"), ("example.com", Some(8080)));
        assert_eq!(split_host("example.com"), ("example.com", None));
        assert_eq!(split_host("[::1]:9000"), ("::1", Some(9000)));
        assert_eq!(split_host("[::1]"), ("::1", None));
        assert_eq!(split_host("host:notaport"), ("host:notaport", None));
    }

    #[test]
    fn unknown_methods_are_named_http() {
        assert_eq!(span_name(method_attribute("GET"), None), "GET");
        assert_eq!(span_name(method_attribute("PURGE"), None), "HTTP");
    }
}
