//! What a Middleware is shown of a request, and what it answers.
//!
//! A view holds only what the Middleware declared it reads: everything here
//! crosses the FFI by value, so a view is the whole of what a binding knows of
//! a request, and nothing it did not ask for is copied.

use std::net::IpAddr;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use pingora::http::ResponseHeader;

use super::interest::Hooks;

/// A request, as the Middleware called for it know it: unique within the
/// process, so a binding serving several gateways may key its per-request
/// state by it alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RequestId(pub u64);

/// The trace a request belongs to, as its edge span continues it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceContext {
    pub traceparent: String,
    pub tracestate: Option<String>,
}

/// A request, as a Middleware is shown it.
#[derive(Debug, Clone, PartialEq)]
pub struct RequestView {
    pub id: RequestId,
    /// The gateway serving it.
    pub gateway: String,
    /// The service it is routed to.
    pub service: String,
    /// The template of the route it matched, as the route spells it.
    pub route: String,
    pub method: String,
    /// As it arrived: not percent-decoded.
    pub path: String,
    pub host: Option<String>,
    pub client_ip: Option<IpAddr>,
    /// The route's path parameters, by the names the route gives them, not
    /// percent-decoded.
    pub params: Vec<(String, String)>,
    /// The declared headers it carries, names lowercase, a header sent more
    /// than once once per value. As earlier Middleware left them; never
    /// `x-encore-*`, which a client may not set and the gateway strips.
    pub headers: Vec<(String, String)>,
    /// The declared query parameters, percent-decoded.
    pub query: Vec<(String, String)>,
    /// The declared cookies.
    pub cookies: Vec<(String, String)>,
    /// The trace of the request's edge span.
    pub trace: Option<TraceContext>,
    /// The Request Context fields earlier Middleware set, by name, each
    /// encoded as on the wire: base64url of its JSON.
    pub context: Vec<(String, String)>,
    /// The hooks it will still be called at for this request.
    pub hooks: Hooks,
}

/// A response, as a Middleware's `response` hook is shown it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseView {
    pub status: u16,
    /// The declared response headers, as later Middleware left them.
    pub headers: Vec<(String, String)>,
}

/// What a `request` hook decides.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Forward the request, as edited.
    Continue(Continue),
    /// Answer it instead: no later Middleware is called, and the request is
    /// not forwarded.
    Respond(Rejection),
}

impl Decision {
    /// Forward the request as it is.
    pub fn proceed() -> Self {
        Decision::Continue(Continue::default())
    }
}

impl From<Continue> for Decision {
    fn from(c: Continue) -> Self {
        Decision::Continue(c)
    }
}

/// A request let through, and what to do to it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Continue {
    /// Edits to the request's headers, applied in order before the next
    /// Middleware sees it.
    pub header_edits: Vec<HeaderEdit>,
    /// Request Context fields to set (`Some`, encoded) or unset (`None`).
    pub context: Vec<(String, Option<String>)>,
    /// Attributes for the request's edge span.
    pub attributes: Vec<(String, AttributeValue)>,
    /// The Middleware's later hooks it does not need for this request.
    pub skip: Hooks,
}

/// An edit to a request's or response's headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderEdit {
    /// Replaces every value of the header with this one.
    Set {
        name: String,
        value: String,
    },
    /// Adds a value, keeping those it has.
    Add {
        name: String,
        value: String,
    },
    Remove {
        name: String,
    },
}

impl HeaderEdit {
    pub fn name(&self) -> &str {
        match self {
            HeaderEdit::Set { name, .. }
            | HeaderEdit::Add { name, .. }
            | HeaderEdit::Remove { name } => name,
        }
    }
}

/// The value of a span attribute.
#[derive(Debug, Clone, PartialEq)]
pub enum AttributeValue {
    String(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

impl From<String> for AttributeValue {
    fn from(v: String) -> Self {
        AttributeValue::String(v)
    }
}

impl From<&str> for AttributeValue {
    fn from(v: &str) -> Self {
        AttributeValue::String(v.to_string())
    }
}

impl From<i64> for AttributeValue {
    fn from(v: i64) -> Self {
        AttributeValue::Int(v)
    }
}

impl From<f64> for AttributeValue {
    fn from(v: f64) -> Self {
        AttributeValue::Float(v)
    }
}

impl From<bool> for AttributeValue {
    fn from(v: bool) -> Self {
        AttributeValue::Bool(v)
    }
}

/// A request a Middleware answers itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub status: u16,
    /// One of Encore's error codes (`"unauthenticated"`). With one, the body
    /// is an Encore error, `{"code", "message", "details": null}`, as a
    /// service writes it, so the caller's client reads it as one; `body` must
    /// then be none.
    pub code: Option<String>,
    pub message: String,
    pub headers: Vec<(String, String)>,
    /// The body, when there is no `code`.
    pub body: Option<Bytes>,
}

impl Rejection {
    /// An Encore error, answered with `status`.
    pub fn error(status: u16, code: impl Into<String>, message: impl Into<String>) -> Self {
        Rejection {
            status,
            code: Some(code.into()),
            message: message.into(),
            headers: Vec::new(),
            body: None,
        }
    }

    /// The response to write, header and body. CORS is the caller's to
    /// apply, as on any response the gateway writes itself.
    pub fn response(&self) -> pingora::Result<(ResponseHeader, Bytes)> {
        let mut resp = ResponseHeader::build(self.status, None)?;
        for (name, value) in &self.headers {
            resp.append_header(name.clone(), value.as_str())?;
        }
        let body = match &self.code {
            Some(code) => {
                resp.insert_header(http::header::CONTENT_TYPE, "application/json")?;
                Bytes::from(error_body(code, &self.message))
            }
            None => self.body.clone().unwrap_or_default(),
        };
        resp.insert_header(http::header::CONTENT_LENGTH, body.len())?;
        Ok((resp, body))
    }
}

/// An error in Encore's JSON form, with its fields in the order the SDK
/// writes them.
fn error_body(code: &str, message: &str) -> Vec<u8> {
    let string = |s: &str| serde_json::Value::from(s).to_string();
    format!(
        r#"{{"code":{},"message":{},"details":null}}"#,
        string(code),
        string(message)
    )
    .into_bytes()
}

/// The codes an Encore error may have.
pub(super) const ERROR_CODES: &[&str] = &[
    "canceled",
    "unknown",
    "invalid_argument",
    "deadline_exceeded",
    "not_found",
    "already_exists",
    "permission_denied",
    "resource_exhausted",
    "failed_precondition",
    "aborted",
    "out_of_range",
    "unimplemented",
    "internal",
    "unavailable",
    "data_loss",
    "unauthenticated",
];

/// A request once it is done, as a `complete` hook is shown it.
#[derive(Debug, Clone, PartialEq)]
pub struct Completed {
    /// The request, as the Middleware's reads show it, with the headers as
    /// they were forwarded.
    pub request: RequestView,
    /// The status written to the client; 0 when none was.
    pub status: u16,
    /// The Middleware that answered the request itself, or `"gateway"` when
    /// the gateway did.
    pub rejected_by: Option<String>,
    /// Why the request failed, when it did.
    pub error: Option<String>,
    pub received: SystemTime,
    /// From its arrival until it was done.
    pub duration: Duration,
    /// How long the service took, when the request reached one.
    pub upstream_duration: Option<Duration>,
    pub request_body_size: u64,
    pub response_body_size: u64,
}

/// What [`Completed::rejected_by`] names when the gateway answered.
pub const REJECTED_BY_GATEWAY: &str = "gateway";
