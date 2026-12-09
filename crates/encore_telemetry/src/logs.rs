//! Log records: the payload events the pipeline exports.

use std::borrow::Cow;
use std::time::SystemTime;

use opentelemetry::logs::{AnyValue, Severity};
use opentelemetry::trace::{SpanId, TraceContextExt, TraceFlags, TraceId};
use opentelemetry::{Context, Key};

/// A payload event's log record.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LogRecord {
    pub event_name: Option<Cow<'static, str>>,
    pub timestamp: Option<SystemTime>,
    /// Now when `None`.
    pub observed_timestamp: Option<SystemTime>,
    pub severity_text: Option<Cow<'static, str>>,
    pub severity_number: Option<Severity>,
    pub body: Option<Body>,
    pub attrs: Vec<(Key, AnyValue)>,
    /// The span the record belongs to; none when `None`.
    pub trace_context: Option<TraceContext>,
}

/// A payload event's content: text, or bytes. Its buffer is moved, never
/// copied, into the exported record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Text(String),
    Bytes(Vec<u8>),
}

impl From<String> for Body {
    fn from(text: String) -> Self {
        Body::Text(text)
    }
}

impl From<&str> for Body {
    fn from(text: &str) -> Self {
        Body::Text(text.to_string())
    }
}

/// A log record's span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: TraceId,
    pub span_id: SpanId,
    pub trace_flags: Option<TraceFlags>,
}

/// The current context's span, if valid.
pub fn current_trace_context() -> Option<TraceContext> {
    let cx = Context::current();
    let span = cx.span();
    let sc = span.span_context();
    sc.is_valid().then(|| TraceContext {
        trace_id: sc.trace_id(),
        span_id: sc.span_id(),
        trace_flags: Some(sc.trace_flags()),
    })
}
