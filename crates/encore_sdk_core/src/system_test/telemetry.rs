//! What a test session recorded for one test: its spans and the lines
//! logged in them, read for what each is — a request a service was handed,
//! a query, a message published or delivered — so that a test can assert on
//! what the app did, and a failed one can say it.
//!
//! The spans come as the session stored them, in OTLP. They are read here,
//! once, for every SDK: each hands a test the same model in its own types,
//! from [`Telemetry::to_json`].

use std::collections::{BTreeMap, HashMap, HashSet};

use prost::Message as _;
use serde::Serialize;

use crate::telemetry::otlp::collector::logs::v1::ExportLogsServiceRequest;
use crate::telemetry::otlp::collector::trace::v1::ExportTraceServiceRequest;
use crate::telemetry::otlp::common::v1::{AnyValue, KeyValue, any_value};
use crate::telemetry::semconv::attr;

/// The instrumentation scope of the spans Encore's proxy and gateways
/// record: each request a service is handed, and each attempt to send it.
#[cfg(test)]
const EDGE_SCOPE: &str = encore_telemetry::scope::GATEWAY_LEGACY;

/// The span a request held for its service to start is recorded as.
const SERVICE_START_SPAN: &str = "encore.service.start";

/// Spans and logs recorded by the test session for a single system test.
#[derive(Debug, Clone, Serialize)]
pub struct Telemetry {
    /// Unique identifier for the test.
    pub test_id: String,
    /// All spans triggered by the test, ordered by start time, including the
    /// test's trace and any Pub/Sub message delivery traces.
    pub spans: Vec<Span>,
    /// Log lines and captured request events from those traces, ordered by
    /// timestamp.
    pub logs: Vec<Log>,
    /// Inter-service requests observed while the test ran that carried neither
    /// a test ID nor a parent trace. When a service drops request context on an
    /// outgoing call, downstream work loses test attribution and runs against
    /// shared data. Stray spans may belong to this test or to a concurrent test.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub strays: Vec<Span>,
    /// Path to the HTML browser replay recording written when the test ends, or
    /// empty if recording is disabled.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub recording: String,
}

/// An inter-service call that dropped its incoming request context (and
/// therefore its test ID). See [`Telemetry::lost_context`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LostContext {
    /// The service that made the call, when it is known: the one whose span
    /// the call is under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub caller: Option<String>,
    /// The service called.
    pub service: String,
    pub method: String,
    pub path: String,
    /// How it was lost: `context_dropped` for a call in its request's trace
    /// without its Request Context, `detached` for one in a trace of its
    /// own, `untraced` for one with no trace.
    pub verdict: String,
    /// Whether the call is known to be the test's: one in its trace. Not
    /// one that is only known to have been made while the test ran.
    pub of_test: bool,
}

impl LostContext {
    fn of(span: &Span, of_test: bool) -> Option<Self> {
        let What::Request {
            service,
            method,
            path,
            caller,
            propagation: Some(verdict),
            ..
        } = &span.what
        else {
            return None;
        };
        if verdict == crate::telemetry::semconv::value::encore_propagation::PROPAGATED {
            return None;
        }
        Some(LostContext {
            // The test's own calls carry it: one that is under the test is
            // a call the test made past Encore's clients.
            caller: caller.clone(),
            service: service.clone(),
            method: method.clone(),
            path: path.clone(),
            verdict: verdict.clone(),
            of_test,
        })
    }

    /// What it is, and what it means for the test.
    pub fn explain(&self) -> String {
        use crate::telemetry::semconv::value::encore_propagation as verdict;
        let Self {
            service,
            method,
            path,
            ..
        } = self;
        let who = match self.caller.as_deref() {
            Some(caller) => format!("{caller} called {service} ({method} {path})"),
            None => format!("{service} was called ({method} {path})"),
        };
        let how = match self.verdict.as_str() {
            verdict::CONTEXT_DROPPED => "without its request's Request Context",
            verdict::DETACHED => {
                "in a trace of its own: its request's context did not reach the HTTP client"
            }
            verdict::UNTRACED => "with no trace context: its HTTP client is not instrumented",
            _ => "without its request's context",
        };
        format!(
            "{who} {how}, so the call carried no test: what {service} did for it was done on \
             the data the services share"
        )
    }
}

/// One span.
#[derive(Debug, Clone, Serialize)]
pub struct Span {
    pub trace_id: String,
    pub span_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    pub name: String,
    pub kind: Kind,
    /// The service that recorded it (`service.name`): the app's name for
    /// the test's own spans.
    pub service: String,
    /// The instrumentation scope that recorded it.
    pub scope: String,
    pub start_unix_nanos: u64,
    pub end_unix_nanos: u64,
    pub status: Status,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub status_message: String,
    pub attributes: BTreeMap<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<Event>,
    /// The spans it is linked to: a delivery's, to the publish of its
    /// message.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<Link>,
    /// What the span is of.
    pub what: What,
}

/// A span's kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Internal,
    Server,
    Client,
    Producer,
    Consumer,
}

/// A span's status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Unset,
    Ok,
    Error,
}

/// An event of a span.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub name: String,
    pub time_unix_nanos: u64,
    pub attributes: BTreeMap<String, serde_json::Value>,
}

/// A link to another span.
#[derive(Debug, Clone, Serialize)]
pub struct Link {
    pub trace_id: String,
    pub span_id: String,
}

/// Classification of a recorded [`Span`] for test assertions.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum What {
    /// The root span representing the test itself.
    Test { name: String },
    /// An HTTP request received by a service or gateway, recorded by the proxy
    /// or gateway regardless of service instrumentation.
    Request {
        /// Target service or gateway name.
        service: String,
        method: String,
        path: String,
        /// Matched route pattern, if known from the service's API spec.
        #[serde(skip_serializing_if = "Option::is_none")]
        route: Option<String>,
        /// Matched endpoint name, if known.
        #[serde(skip_serializing_if = "Option::is_none")]
        endpoint: Option<String>,
        /// HTTP response status code, or `0` if no response was sent.
        status: u16,
        /// Calling service name, `"test"` for the test itself, or `None` if
        /// the parent span is not present.
        #[serde(skip_serializing_if = "Option::is_none")]
        caller: Option<String>,
        /// Cold-start wait duration in nanoseconds, if the service had to start.
        #[serde(skip_serializing_if = "Option::is_none")]
        cold_start_nanos: Option<u64>,
        /// Context propagation verdict recorded by the proxy (for example,
        /// `"propagated"`).
        #[serde(skip_serializing_if = "Option::is_none")]
        propagation: Option<String>,
    },
    /// A database query executed by a service or by the test.
    Query {
        database: String,
        /// Short summary of the operation (for example, `INSERT charges`).
        summary: String,
        statement: String,
    },
    /// A Pub/Sub message published to a topic.
    Publish { topic: String, message_id: String },
    /// A single Pub/Sub delivery attempt to a subscription.
    Delivery {
        topic: String,
        subscription: String,
        message_id: String,
        /// 1-based delivery attempt number.
        attempt: u32,
        /// Whether the subscription handler succeeded.
        handled: bool,
    },
    /// Internal proxy or gateway forwarding/startup work associated with a
    /// request.
    Hop,
    /// Any other span (custom application spans, cache commands, connections).
    Other,
}

/// The spans of one kind a [`Telemetry`] accessor goes through, with the
/// names each must have.
#[derive(Clone)]
struct Selection<'a> {
    spans: std::slice::Iter<'a, Span>,
    wanted: Vec<(Field, String)>,
}

/// A field of [`What`] a selection narrows by.
#[derive(Clone, Copy)]
enum Field {
    Service,
    Endpoint,
    Caller,
    Database,
    Topic,
    Subscription,
}

impl<'a> Selection<'a> {
    fn new(spans: &'a [Span]) -> Self {
        Selection {
            spans: spans.iter(),
            wanted: Vec::new(),
        }
    }

    fn want(mut self, field: Field, name: impl Into<String>) -> Self {
        self.wanted.push((field, name.into()));
        self
    }

    /// The next span `is` of the kind, with the names wanted.
    fn next(&mut self, is: fn(&What) -> bool) -> Option<&'a Span> {
        let wanted = &self.wanted;
        self.spans.by_ref().find(|span| {
            is(&span.what)
                && wanted
                    .iter()
                    .all(|(field, name)| field_of(&span.what, *field) == Some(name.as_str()))
        })
    }
}

/// `what`'s value of `field`, if it has one.
fn field_of(what: &What, field: Field) -> Option<&str> {
    match (what, field) {
        (What::Request { service, .. }, Field::Service) => Some(service),
        (What::Request { endpoint, .. }, Field::Endpoint) => endpoint.as_deref(),
        (What::Request { caller, .. }, Field::Caller) => caller.as_deref(),
        (What::Query { database, .. }, Field::Database) => Some(database),
        (What::Publish { topic, .. } | What::Delivery { topic, .. }, Field::Topic) => Some(topic),
        (What::Delivery { subscription, .. }, Field::Subscription) => Some(subscription),
        _ => None,
    }
}

/// Declares an accessor's iterator: the spans `is` says are of its kind,
/// with a method for each field it narrows by.
macro_rules! selection {
    ($(#[$doc:meta])* $name:ident, $is:expr, { $($(#[$fdoc:meta])* $method:ident => $field:ident,)* }) => {
        $(#[$doc])*
        #[derive(Clone)]
        pub struct $name<'a>(Selection<'a>);

        impl<'a> $name<'a> {
            $(
                $(#[$fdoc])*
                pub fn $method(self, name: impl Into<String>) -> Self {
                    $name(self.0.want(Field::$field, name))
                }
            )*
        }

        impl<'a> Iterator for $name<'a> {
            type Item = &'a Span;

            fn next(&mut self) -> Option<&'a Span> {
                self.0.next($is)
            }
        }
    };
}

selection!(
    /// The requests of a [`Telemetry`], from [`Telemetry::requests`].
    Requests, |what| matches!(what, What::Request { .. }), {
        /// Only those handed to the service `name`, or taken by the gateway
        /// `name`.
        service => Service,
        /// Only those that matched the endpoint `name`.
        endpoint => Endpoint,
        /// Only those made by the service `name`, or by the test itself for
        /// `test`.
        caller => Caller,
    }
);

selection!(
    /// The queries of a [`Telemetry`], from [`Telemetry::queries`].
    Queries, |what| matches!(what, What::Query { .. }), {
        /// Only those run on the database `name`.
        database => Database,
    }
);

selection!(
    /// The publishes of a [`Telemetry`], from [`Telemetry::publishes`].
    Publishes, |what| matches!(what, What::Publish { .. }), {
        /// Only those to the topic `name`.
        topic => Topic,
    }
);

selection!(
    /// The deliveries of a [`Telemetry`], from [`Telemetry::deliveries`].
    Deliveries, |what| matches!(what, What::Delivery { .. }), {
        /// Only those of messages published to the topic `name`.
        topic => Topic,
        /// Only those to the subscription `name`.
        subscription => Subscription,
    }
);

/// A line a service logged, or something Encore captured of a request.
#[derive(Debug, Clone, Serialize)]
pub struct Log {
    pub time_unix_nanos: u64,
    /// `error`, `warn`, `info`, `debug` or `trace`; empty when unknown.
    pub level: String,
    pub body: String,
    pub service: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub trace_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub span_id: String,
    /// The name of the event it is, for one that is no line.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub event_name: String,
    pub attributes: BTreeMap<String, serde_json::Value>,
}

/// The test's own span, for telemetry read while the test runs: the span is
/// exported when it ends, so it is not among what the session has yet.
pub struct OwnSpan<'a> {
    pub name: &'a str,
    pub service: &'a str,
    pub trace_id: String,
    pub span_id: String,
    pub start_unix_nanos: u64,
}

impl Telemetry {
    /// Reads what the session answered a telemetry request with: `spans`,
    /// an encoded `ExportTraceServiceRequest`, and `logs`, an encoded
    /// `ExportLogsServiceRequest`. `own` is the test's span, added where
    /// the session does not have it.
    pub fn decode(
        test_id: &str,
        spans: &[u8],
        logs: &[u8],
        own: Option<OwnSpan<'_>>,
    ) -> anyhow::Result<Telemetry> {
        let exported = ExportTraceServiceRequest::decode(spans)?;
        let mut out: Vec<Span> = Vec::new();
        for resource_spans in exported.resource_spans {
            let service = resource_spans
                .resource
                .as_ref()
                .and_then(|r| string_attr(&r.attributes, attr::SERVICE_NAME))
                .unwrap_or_default();
            for scope_spans in resource_spans.scope_spans {
                let scope = scope_spans.scope.map(|s| s.name).unwrap_or_default();
                for span in scope_spans.spans {
                    use crate::telemetry::otlp::trace::v1::span::SpanKind;
                    use crate::telemetry::otlp::trace::v1::status::StatusCode;
                    let kind = match span.kind() {
                        SpanKind::Server => Kind::Server,
                        SpanKind::Client => Kind::Client,
                        SpanKind::Producer => Kind::Producer,
                        SpanKind::Consumer => Kind::Consumer,
                        SpanKind::Internal | SpanKind::Unspecified => Kind::Internal,
                    };
                    let (status, status_message) = match span.status {
                        Some(status) => (
                            match status.code() {
                                StatusCode::Ok => Status::Ok,
                                StatusCode::Error => Status::Error,
                                StatusCode::Unset => Status::Unset,
                            },
                            status.message,
                        ),
                        None => (Status::Unset, String::new()),
                    };
                    out.push(Span {
                        trace_id: hex(&span.trace_id),
                        span_id: hex(&span.span_id),
                        parent_span_id: Some(hex(&span.parent_span_id)).filter(|id| !id.is_empty()),
                        name: span.name,
                        kind,
                        service: service.clone(),
                        scope: scope.clone(),
                        start_unix_nanos: span.start_time_unix_nano,
                        end_unix_nanos: span.end_time_unix_nano,
                        status,
                        status_message,
                        attributes: attributes(span.attributes),
                        events: span
                            .events
                            .into_iter()
                            .map(|event| Event {
                                name: event.name,
                                time_unix_nanos: event.time_unix_nano,
                                attributes: attributes(event.attributes),
                            })
                            .collect(),
                        links: span
                            .links
                            .into_iter()
                            .map(|link| Link {
                                trace_id: hex(&link.trace_id),
                                span_id: hex(&link.span_id),
                            })
                            .collect(),
                        what: What::Other,
                    });
                }
            }
        }
        // A trace is listed once for each of its resources' spans.
        let mut seen = HashSet::new();
        out.retain(|span| seen.insert((span.trace_id.clone(), span.span_id.clone())));
        if let Some(own) = own
            && !out.iter().any(|span| span.span_id == own.span_id)
        {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or_default();
            out.push(Span {
                trace_id: own.trace_id,
                span_id: own.span_id,
                parent_span_id: None,
                name: own.name.to_string(),
                kind: Kind::Internal,
                service: own.service.to_string(),
                scope: encore_telemetry::scope::SDK.to_string(),
                start_unix_nanos: own.start_unix_nanos,
                end_unix_nanos: now,
                status: Status::Unset,
                status_message: String::new(),
                attributes: BTreeMap::from([
                    (attr::ENCORE_TEST_ID.to_string(), test_id.into()),
                    (attr::ENCORE_TEST_NAME.to_string(), own.name.into()),
                ]),
                events: Vec::new(),
                links: Vec::new(),
                what: What::Other,
            });
        }
        out.sort_by(|a, b| (a.start_unix_nanos, &a.span_id).cmp(&(b.start_unix_nanos, &b.span_id)));
        classify(&mut out);

        let exported = ExportLogsServiceRequest::decode(logs)?;
        let mut lines: Vec<Log> = Vec::new();
        for resource_logs in exported.resource_logs {
            let service = resource_logs
                .resource
                .as_ref()
                .and_then(|r| string_attr(&r.attributes, attr::SERVICE_NAME))
                .unwrap_or_default();
            for scope_logs in resource_logs.scope_logs {
                for record in scope_logs.log_records {
                    lines.push(Log {
                        time_unix_nanos: match record.time_unix_nano {
                            0 => record.observed_time_unix_nano,
                            time => time,
                        },
                        level: level(record.severity_number),
                        body: record.body.map(text).unwrap_or_default(),
                        service: service.clone(),
                        trace_id: hex(&record.trace_id),
                        span_id: hex(&record.span_id),
                        event_name: record.event_name,
                        attributes: attributes(record.attributes),
                    });
                }
            }
        }
        lines.sort_by_key(|line| line.time_unix_nanos);
        Ok(Telemetry {
            test_id: test_id.to_string(),
            spans: out,
            logs: lines,
            strays: Vec::new(),
            recording: String::new(),
        })
    }

    /// The requests services were handed, and gateways took, in order.
    /// Narrowed by [`Requests::service`], [`Requests::endpoint`] and
    /// [`Requests::caller`]:
    ///
    /// ```ignore
    /// assert_eq!(recorded.requests().service("catalog").caller("test").count(), 1);
    /// ```
    pub fn requests(&self) -> Requests<'_> {
        Requests(Selection::new(&self.spans))
    }

    /// The queries run on the app's databases, in order. Narrowed by
    /// [`Queries::database`].
    pub fn queries(&self) -> Queries<'_> {
        Queries(Selection::new(&self.spans))
    }

    /// The messages published, in order. Narrowed by [`Publishes::topic`].
    pub fn publishes(&self) -> Publishes<'_> {
        Publishes(Selection::new(&self.spans))
    }

    /// The deliveries of messages to subscriptions, an attempt each, in
    /// order. Narrowed by [`Deliveries::topic`] and
    /// [`Deliveries::subscription`].
    pub fn deliveries(&self) -> Deliveries<'_> {
        Deliveries(Selection::new(&self.spans))
    }

    /// What went wrong in what the test caused, a line each: requests
    /// answered with a server error, spans that failed, deliveries the
    /// handler did not handle, calls between services that lost their
    /// request's context, and lines logged as errors.
    pub fn errors(&self) -> Vec<String> {
        let mut errors = Vec::new();
        for span in &self.spans {
            match &span.what {
                What::Request {
                    service,
                    method,
                    path,
                    status,
                    caller,
                    ..
                } => {
                    if *status >= 500 || (*status == 0 && span.status == Status::Error) {
                        let outcome = match status {
                            0 => span.status_message.clone(),
                            status => status.to_string(),
                        };
                        errors.push(format!("{method} {service} {path}: {outcome}"));
                    }
                    // Not what the test itself calls with a client of its
                    // own: that is the test's choice.
                    let from_a_service = caller.as_deref().is_some_and(|caller| caller != "test");
                    if let Some(lost) = LostContext::of(span, true).filter(|_| from_a_service) {
                        errors.push(lost.explain());
                    }
                }
                What::Delivery {
                    topic,
                    subscription,
                    attempt,
                    handled: false,
                    ..
                } => errors.push(format!(
                    "delivery of {topic} to {}.{subscription} failed (attempt {attempt}): {}",
                    span.service, span.status_message
                )),
                What::Test { .. } | What::Hop => {}
                _ if span.status == Status::Error => errors.push(format!(
                    "{}: {} failed: {}",
                    span.service, span.name, span.status_message
                )),
                _ => {}
            }
        }
        for line in &self.logs {
            if line.level == "error" && line.event_name.is_empty() {
                errors.push(format!("{}: {}", line.service, line.body));
            }
        }
        errors
    }

    /// The calls between services that lost their request's context, and
    /// with it the test: those in the test's own traces
    /// ([`of_test`](LostContext::of_test)), which a service made for the
    /// test, then those that are only known to have been made while it ran
    /// ([`strays`](Self::strays)), each kind of call once.
    ///
    /// What a service does for a call that carries no test it does on the
    /// data the services share: a test that finds its own data without
    /// what it expected finds why here.
    pub fn lost_context(&self) -> Vec<LostContext> {
        let of_test = self.spans.iter().filter_map(|span| {
            LostContext::of(span, true).filter(|lost| lost.caller.as_deref() != Some("test"))
        });
        let strays = self
            .strays
            .iter()
            .filter_map(|span| LostContext::of(span, false));
        let mut lost: Vec<LostContext> = Vec::new();
        for call in of_test.chain(strays) {
            if !lost.contains(&call) {
                lost.push(call);
            }
        }
        lost
    }

    /// With the spans of the calls that carried no test while the test ran,
    /// as the session answers them: an encoded OTLP
    /// `ExportTraceServiceRequest`. What cannot be read is none.
    pub fn with_strays(mut self, strays: &[u8]) -> Self {
        if let Ok(strays) = Telemetry::decode("", strays, &[], None) {
            self.strays = strays
                .spans
                .into_iter()
                .filter(|span| LostContext::of(span, false).is_some())
                .collect();
        }
        self
    }

    /// With where the recording of the test's browser will be, as the
    /// session answers it: empty for a test with none.
    pub fn with_recording(mut self, recording: String) -> Self {
        self.recording = recording;
        self
    }

    /// What the test caused, as a tree: each request and what the service
    /// did for it, then each delivery, with statuses and how long each
    /// took. Under it, the calls between services that lost the test
    /// ([`lost_context`](Self::lost_context)). What a failed test prints.
    pub fn render(&self) -> String {
        let mut out = self.tree(true);
        let lost = self.lost_context();
        let (of_test, strays): (Vec<_>, Vec<_>) = lost.iter().partition(|lost| lost.of_test);
        if !of_test.is_empty() {
            out.push_str("\nCalls made for this test that did not carry it:\n");
            for lost in of_test {
                out.push_str(&format!("  {}\n", lost.explain()));
            }
        }
        if !strays.is_empty() {
            out.push_str(
                "\nCalls that carried no test while this test ran (this test's, or another's \
                 running beside it):\n",
            );
            for lost in strays {
                out.push_str(&format!("  {}\n", lost.explain()));
            }
        }
        if !self.recording.is_empty() {
            // Written when the test ends, and only if it is kept: for a
            // test that failed, unless the test asked otherwise.
            out.push_str(&format!(
                "\nRecording of the browser, if the test fails: {}\n",
                self.recording
            ));
        }
        out
    }

    /// [`render`](Self::render) without what differs between runs — ids,
    /// times, how long anything took, cold starts — for a snapshot of which
    /// services a flow touches, and in what order. Spans beside each other
    /// that overlap in time are listed by name, so concurrent calls give
    /// one shape.
    pub fn shape(&self) -> String {
        self.tree(false)
    }

    fn tree(&self, timed: bool) -> String {
        let shown: Vec<&Span> = self.spans.iter().filter(|span| span.shown()).collect();
        let by_id: HashMap<&str, &Span> = self
            .spans
            .iter()
            .map(|span| (span.span_id.as_str(), span))
            .collect();
        // Each shown span under its nearest shown ancestor.
        let mut children: HashMap<Option<&str>, Vec<&Span>> = HashMap::new();
        for span in &shown {
            let mut parent = span.parent_span_id.as_deref();
            while let Some(id) = parent {
                match by_id.get(id) {
                    Some(above) if above.shown() => break,
                    Some(above) => parent = above.parent_span_id.as_deref(),
                    None => parent = None,
                }
            }
            // A delivery is a trace of its own: listed under the test.
            let parent = parent.or_else(|| {
                self.spans
                    .iter()
                    .find(|s| matches!(s.what, What::Test { .. }) && s.span_id != span.span_id)
                    .map(|test| test.span_id.as_str())
            });
            children.entry(parent).or_default().push(span);
        }
        let mut out = String::new();
        let roots = children.remove(&None).unwrap_or_default();
        self.write_level(&mut out, roots, &mut children, 0, timed);
        out
    }

    fn write_level<'a>(
        &self,
        out: &mut String,
        mut spans: Vec<&'a Span>,
        children: &mut HashMap<Option<&'a str>, Vec<&'a Span>>,
        depth: usize,
        timed: bool,
    ) {
        spans.sort_by_key(|span| span.start_unix_nanos);
        if !timed {
            // Spans that overlap ran at once: their order is the scheduler's.
            let mut ordered: Vec<&Span> = Vec::with_capacity(spans.len());
            let mut group: Vec<&Span> = Vec::new();
            let mut group_end = 0;
            for span in spans {
                if !group.is_empty() && span.start_unix_nanos >= group_end {
                    group.sort_by_key(|s| s.line(false));
                    ordered.append(&mut group);
                    group_end = 0;
                }
                group_end = group_end.max(span.end_unix_nanos);
                group.push(span);
            }
            group.sort_by_key(|s| s.line(false));
            ordered.append(&mut group);
            spans = ordered;
        }
        for span in spans {
            out.push_str(&"  ".repeat(depth));
            out.push_str(&span.line(timed));
            out.push('\n');
            if timed {
                for line in self.logs.iter().filter(|line| {
                    line.span_id == span.span_id
                        && line.event_name.is_empty()
                        && matches!(line.level.as_str(), "error" | "warn")
                }) {
                    out.push_str(&"  ".repeat(depth + 1));
                    out.push_str(&format!("{}: {}\n", line.level, line.body));
                }
            }
            let below = children
                .remove(&Some(span.span_id.as_str()))
                .unwrap_or_default();
            self.write_level(out, below, children, depth + 1, timed);
        }
    }

    /// The telemetry as JSON, for an SDK to hand a test in its own types:
    /// the spans and lines, with [`render`](Self::render),
    /// [`shape`](Self::shape) and [`errors`](Self::errors) worked out.
    pub fn to_json(&self) -> String {
        #[derive(Serialize)]
        struct Wire<'a> {
            #[serde(flatten)]
            telemetry: &'a Telemetry,
            rendered: String,
            shape: String,
            errors: Vec<String>,
            #[serde(skip_serializing_if = "Vec::is_empty")]
            lost_context: Vec<LostContext>,
        }
        serde_json::to_string(&Wire {
            telemetry: self,
            rendered: self.render(),
            shape: self.shape(),
            errors: self.errors(),
            lost_context: self.lost_context(),
        })
        .unwrap_or_else(|_| "{}".to_string())
    }
}

impl Span {
    /// How long it took.
    pub fn duration_nanos(&self) -> u64 {
        self.end_unix_nanos.saturating_sub(self.start_unix_nanos)
    }

    /// Whether the tree of what a test caused has a line for it: not the
    /// proxy's own doing on a request's way, which is the request's.
    fn shown(&self) -> bool {
        match &self.what {
            What::Hop => false,
            // A connection being opened is when, not what.
            What::Other => {
                !(encore_telemetry::scope::is_runtime(&self.scope)
                    && self.name.starts_with("connect "))
            }
            _ => true,
        }
    }

    /// The span's line in the tree.
    fn line(&self, timed: bool) -> String {
        let took = |nanos: u64| format!("{}ms", nanos / 1_000_000);
        let mut line = match &self.what {
            What::Test { name } => format!("test {name}"),
            What::Request {
                service,
                method,
                path,
                route,
                status,
                cold_start_nanos,
                ..
            } => {
                // The route where a spec gives one: a path may hold an id.
                let at = match (timed, route) {
                    (false, Some(route)) if !route.contains("{*") => route,
                    _ => path,
                };
                let mut line = format!("{method} {service} {at}");
                if *status > 0 {
                    line.push_str(&format!(" {status}"));
                }
                if let (true, Some(cold)) = (timed, cold_start_nanos) {
                    line.push_str(&format!(" (cold start {})", took(*cold)));
                }
                if LostContext::of(self, true)
                    .is_some_and(|lost| lost.caller.as_deref() != Some("test"))
                {
                    line.push_str(" [the test's context was lost]");
                }
                line
            }
            What::Query { summary, .. } => summary.clone(),
            What::Publish { topic, .. } => format!("publish {topic}"),
            What::Delivery {
                topic,
                subscription,
                attempt,
                handled,
                ..
            } => {
                let mut line = format!("deliver {topic} → {}.{subscription}", self.service);
                if timed || *attempt > 1 {
                    line.push_str(&format!(" attempt {attempt}"));
                }
                line.push_str(match handled {
                    true => ": handled",
                    false => ": failed",
                });
                line
            }
            What::Hop | What::Other => match self.service.is_empty() {
                true => self.name.clone(),
                false => format!("{}: {}", self.service, self.name),
            },
        };
        if timed {
            if !matches!(self.what, What::Test { .. }) {
                line.push_str(&format!("  {}", took(self.duration_nanos())));
            }
            if self.status == Status::Error && !self.status_message.is_empty() {
                line.push_str(&format!("  error: {}", self.status_message));
            }
        }
        line
    }

    fn text(&self, key: &str) -> String {
        match self.attributes.get(key) {
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        }
    }

    fn number(&self, key: &str) -> u64 {
        self.attributes
            .get(key)
            .and_then(|v| v.as_u64())
            .unwrap_or_default()
    }
}

/// Works out what each span is of.
fn classify(spans: &mut [Span]) {
    // Who recorded each span, to say who made a request.
    let recorded_by: HashMap<String, (String, bool)> = spans
        .iter()
        .map(|span| {
            let test = span.attributes.contains_key(attr::ENCORE_TEST_NAME);
            (span.span_id.clone(), (span.service.clone(), test))
        })
        .collect();
    // How long each request was held for its service to start.
    let held: HashMap<String, u64> = spans
        .iter()
        .filter(|span| span.name == SERVICE_START_SPAN)
        .filter_map(|span| Some((span.parent_span_id.clone()?, span.duration_nanos())))
        .collect();
    for span in spans.iter_mut() {
        let edge = encore_telemetry::scope::is_gateway_hop(&span.scope)
            || (span.scope == encore_telemetry::scope::RUNTIME
                && matches!(span.kind, Kind::Server | Kind::Client)
                && span.attributes.contains_key(attr::HTTP_REQUEST_METHOD)
                && !span
                    .attributes
                    .contains_key(attr::ENCORE_PUBSUB_SUBSCRIPTION)
                && !span.attributes.contains_key(attr::ENCORE_CALL_CLIENT_KIND));
        span.what = if span.attributes.contains_key(attr::ENCORE_TEST_NAME)
            && span.kind == Kind::Internal
        {
            What::Test {
                name: span.text(attr::ENCORE_TEST_NAME),
            }
        } else if edge && span.kind == Kind::Server {
            let caller = span
                .parent_span_id
                .as_ref()
                .and_then(|parent| recorded_by.get(parent))
                .map(|(service, test)| match test {
                    true => "test".to_string(),
                    false => service.clone(),
                });
            What::Request {
                service: Some(span.text(attr::ENCORE_TARGET_SERVICE_NAME))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| span.service.clone()),
                method: span.text(attr::HTTP_REQUEST_METHOD),
                path: span.text(attr::URL_PATH),
                route: Some(span.text(attr::HTTP_ROUTE)).filter(|route| !route.is_empty()),
                endpoint: Some(span.text(attr::ENCORE_ENDPOINT_NAME))
                    .filter(|name| !name.is_empty()),
                status: span.number(attr::HTTP_RESPONSE_STATUS_CODE) as u16,
                caller,
                cold_start_nanos: held.get(&span.span_id).copied(),
                propagation: Some(span.text(attr::ENCORE_PROPAGATION))
                    .filter(|verdict| !verdict.is_empty()),
            }
        } else if edge {
            What::Hop
        } else if span.kind == Kind::Consumer
            && span
                .attributes
                .contains_key(attr::ENCORE_PUBSUB_SUBSCRIPTION)
        {
            What::Delivery {
                topic: span.text(attr::ENCORE_PUBSUB_TOPIC),
                subscription: span.text(attr::ENCORE_PUBSUB_SUBSCRIPTION),
                message_id: span.text(attr::ENCORE_PUBSUB_MESSAGE_ID),
                attempt: span.number(attr::ENCORE_PUBSUB_DELIVERY_ATTEMPT).max(1) as u32,
                handled: span.status != Status::Error,
            }
        } else if span.kind == Kind::Producer
            && span.attributes.contains_key(attr::ENCORE_PUBSUB_TOPIC)
        {
            What::Publish {
                topic: span.text(attr::ENCORE_PUBSUB_TOPIC),
                message_id: span.text(attr::ENCORE_PUBSUB_MESSAGE_ID),
            }
        } else if span.attributes.contains_key(attr::DB_QUERY_TEXT)
            || span.attributes.contains_key(attr::DB_QUERY_SUMMARY)
        {
            What::Query {
                database: span.text(attr::DB_NAMESPACE),
                summary: match span.text(attr::DB_QUERY_SUMMARY) {
                    summary if summary.is_empty() => span.name.clone(),
                    summary => summary,
                },
                statement: span.text(attr::DB_QUERY_TEXT),
            }
        } else {
            What::Other
        };
    }
}

fn string_attr(attributes: &[KeyValue], key: &str) -> Option<String> {
    attributes
        .iter()
        .find(|kv| kv.key == key)
        .and_then(|kv| kv.value.clone())
        .map(text)
}

fn attributes(attributes: Vec<KeyValue>) -> BTreeMap<String, serde_json::Value> {
    attributes
        .into_iter()
        .filter_map(|kv| Some((kv.key, json(kv.value?))))
        .collect()
}

/// An attribute's value as JSON.
fn json(value: AnyValue) -> serde_json::Value {
    use any_value::Value;
    match value.value {
        Some(Value::StringValue(s)) => s.into(),
        Some(Value::BoolValue(b)) => b.into(),
        Some(Value::IntValue(i)) => i.into(),
        Some(Value::DoubleValue(d)) => d.into(),
        Some(Value::ArrayValue(array)) => {
            serde_json::Value::Array(array.values.into_iter().map(json).collect())
        }
        Some(Value::KvlistValue(list)) => serde_json::Value::Object(
            list.values
                .into_iter()
                .filter_map(|kv| Some((kv.key, json(kv.value?))))
                .collect(),
        ),
        Some(Value::BytesValue(bytes)) => hex(bytes).into(),
        _ => serde_json::Value::Null,
    }
}

/// An attribute's value as text.
fn text(value: AnyValue) -> String {
    match json(value) {
        serde_json::Value::String(s) => s,
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// A severity number's level, as Encore's loggers name them.
fn level(severity: i32) -> String {
    match severity {
        1..=4 => "trace",
        5..=8 => "debug",
        9..=12 => "info",
        13..=16 => "warn",
        17..=24 => "error",
        _ => "",
    }
    .to_string()
}

/// Bytes in lowercase hex, as trace and span ids are written.
fn hex(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write as _;
    bytes.as_ref().iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::otlp::common::v1::InstrumentationScope;
    use crate::telemetry::otlp::resource::v1::Resource;
    use crate::telemetry::otlp::trace::v1::span::SpanKind;
    use crate::telemetry::otlp::trace::v1::{self as otlp, ResourceSpans, ScopeSpans};

    const MS: u64 = 1_000_000;

    fn string(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.to_string())),
            }),
        }
    }

    fn int(key: &str, value: i64) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(any_value::Value::IntValue(value)),
            }),
        }
    }

    /// A span of trace `trace`, from `start` to `end` milliseconds.
    #[allow(clippy::too_many_arguments)]
    fn span(
        trace: u8,
        id: u8,
        parent: u8,
        name: &str,
        kind: SpanKind,
        (start, end): (u64, u64),
        attributes: Vec<KeyValue>,
    ) -> otlp::Span {
        otlp::Span {
            trace_id: vec![trace; 16],
            span_id: vec![id; 8],
            parent_span_id: match parent {
                0 => Vec::new(),
                parent => vec![parent; 8],
            },
            name: name.to_string(),
            kind: kind as i32,
            start_time_unix_nano: start * MS,
            end_time_unix_nano: end * MS,
            attributes,
            ..Default::default()
        }
    }

    fn of(service: &str, scope: &str, spans: Vec<otlp::Span>) -> ResourceSpans {
        ResourceSpans {
            resource: Some(Resource {
                attributes: vec![string(attr::SERVICE_NAME, service)],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: scope.to_string(),
                    ..Default::default()
                }),
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    fn id(byte: u8) -> String {
        hex([byte; 8])
    }

    /// A test (span 1 of trace 1, not exported yet) that placed an order:
    /// the proxy handed `orders` the request after holding it for a cold
    /// start, `orders` queried and published, and `billing`'s subscription
    /// failed the message once and then handled it.
    fn recorded() -> Telemetry {
        let request = vec![
            string(attr::HTTP_REQUEST_METHOD, "POST"),
            string(attr::URL_PATH, "/orders/42"),
            string(attr::HTTP_ROUTE, "/orders/{id}"),
            int(attr::HTTP_RESPONSE_STATUS_CODE, 201),
            string(attr::ENCORE_PROPAGATION, "propagated"),
        ];
        let delivery = |attempt| {
            vec![
                string(attr::ENCORE_PUBSUB_TOPIC, "order-placed"),
                string(attr::ENCORE_PUBSUB_SUBSCRIPTION, "charge"),
                string(attr::ENCORE_PUBSUB_MESSAGE_ID, "m1"),
                int(attr::ENCORE_PUBSUB_DELIVERY_ATTEMPT, attempt),
            ]
        };
        let mut failed = span(
            2,
            20,
            0,
            "process charge",
            SpanKind::Consumer,
            (60, 70),
            delivery(1),
        );
        failed.status = Some(otlp::Status {
            code: otlp::status::StatusCode::Error as i32,
            message: "card declined".to_string(),
        });
        let spans = ExportTraceServiceRequest {
            resource_spans: vec![
                of(
                    "orders",
                    encore_telemetry::scope::GATEWAY_EDGE,
                    vec![
                        span(
                            1,
                            2,
                            1,
                            "POST /orders/42",
                            SpanKind::Server,
                            (10, 50),
                            request,
                        ),
                        span(
                            1,
                            3,
                            2,
                            SERVICE_START_SPAN,
                            SpanKind::Internal,
                            (10, 30),
                            vec![],
                        ),
                        span(1, 4, 2, "POST orders", SpanKind::Client, (30, 50), vec![]),
                    ],
                ),
                of(
                    "orders",
                    "axum",
                    vec![span(
                        1,
                        5,
                        4,
                        "POST /orders/{id}",
                        SpanKind::Server,
                        (31, 49),
                        vec![],
                    )],
                ),
                of(
                    "orders",
                    "encore",
                    vec![
                        span(
                            1,
                            6,
                            5,
                            "connect orders",
                            SpanKind::Client,
                            (32, 33),
                            vec![],
                        ),
                        span(
                            1,
                            7,
                            5,
                            "INSERT orders",
                            SpanKind::Client,
                            (33, 35),
                            vec![
                                string(attr::DB_NAMESPACE, "orders"),
                                string(attr::DB_QUERY_SUMMARY, "INSERT orders"),
                                string(attr::DB_QUERY_TEXT, "INSERT INTO orders VALUES ($1)"),
                            ],
                        ),
                        span(
                            1,
                            8,
                            5,
                            "publish order-placed",
                            SpanKind::Producer,
                            (36, 40),
                            vec![
                                string(attr::ENCORE_PUBSUB_TOPIC, "order-placed"),
                                string(attr::ENCORE_PUBSUB_MESSAGE_ID, "m1"),
                            ],
                        ),
                    ],
                ),
                of(
                    "billing",
                    "encore",
                    vec![
                        failed,
                        span(
                            3,
                            30,
                            0,
                            "process charge",
                            SpanKind::Consumer,
                            (80, 95),
                            delivery(2),
                        ),
                    ],
                ),
            ],
        };
        let own = OwnSpan {
            name: "places_an_order",
            service: "shop",
            trace_id: hex([1; 16]),
            span_id: id(1),
            start_unix_nanos: 5 * MS,
        };
        Telemetry::decode("t1", &spans.encode_to_vec(), &[], Some(own)).unwrap()
    }

    #[test]
    fn each_span_is_read_for_what_it_is() {
        let recorded = recorded();
        // The test's own span is added: it has not ended, so it was not
        // among what the session had.
        assert_eq!(
            recorded.spans[0].what,
            What::Test {
                name: "places_an_order".to_string()
            }
        );

        let requests: Vec<&Span> = recorded.requests().collect();
        assert_eq!(requests.len(), 1, "the service's own span is not one");
        assert_eq!(
            requests[0].what,
            What::Request {
                service: "orders".to_string(),
                method: "POST".to_string(),
                path: "/orders/42".to_string(),
                route: Some("/orders/{id}".to_string()),
                endpoint: None,
                status: 201,
                caller: Some("test".to_string()),
                cold_start_nanos: Some(20 * MS),
                propagation: Some("propagated".to_string()),
            }
        );
        let what = |id: u8| {
            &recorded
                .spans
                .iter()
                .find(|s| s.span_id == self::id(id))
                .unwrap()
                .what
        };
        // The proxy's sending the request on, and its hold, are the
        // request's.
        assert_eq!((what(3), what(4)), (&What::Hop, &What::Hop));
        assert_eq!(what(5), &What::Other);
        assert!(matches!(what(7), What::Query { database, .. } if database == "orders"));
        assert_eq!(recorded.queries().count(), 1);
        assert_eq!(recorded.publishes().count(), 1);
        let attempts: Vec<(u32, bool)> = recorded
            .deliveries()
            .map(|d| match d.what {
                What::Delivery {
                    attempt, handled, ..
                } => (attempt, handled),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(attempts, [(1, false), (2, true)]);
    }

    #[test]
    fn the_accessors_narrow_by_name() {
        let recorded = recorded();
        assert_eq!(recorded.requests().service("orders").count(), 1);
        assert_eq!(recorded.requests().service("billing").count(), 0);
        assert_eq!(
            recorded.requests().service("orders").caller("test").count(),
            1
        );
        assert_eq!(recorded.requests().caller("orders").count(), 0);
        // A request whose endpoint is unknown has none to match.
        assert_eq!(recorded.requests().endpoint("place").count(), 0);
        assert_eq!(recorded.queries().database("orders").count(), 1);
        assert_eq!(recorded.queries().database("billing").count(), 0);
        assert_eq!(recorded.publishes().topic("order-placed").count(), 1);
        assert_eq!(recorded.deliveries().topic("order-placed").count(), 2);
        assert_eq!(
            recorded
                .deliveries()
                .topic("order-placed")
                .subscription("charge")
                .count(),
            2
        );
        assert_eq!(recorded.deliveries().subscription("refund").count(), 0);
    }

    #[test]
    fn a_test_is_rendered_as_the_tree_of_what_it_caused() {
        let recorded = recorded();
        // A request and what its service did; the deliveries, traces of
        // their own, under the test. The hops and the connect have no line.
        assert_eq!(
            recorded.render(),
            "test places_an_order\n\
             \x20 POST orders /orders/42 201 (cold start 20ms)  40ms\n\
             \x20   orders: POST /orders/{id}  18ms\n\
             \x20     INSERT orders  2ms\n\
             \x20     publish order-placed  4ms\n\
             \x20 deliver order-placed → billing.charge attempt 1: failed  10ms  error: card declined\n\
             \x20 deliver order-placed → billing.charge attempt 2: handled  15ms\n"
        );
        // The shape has nothing that differs between runs: the route for
        // the path, no times, no cold start.
        assert_eq!(
            recorded.shape(),
            "test places_an_order\n\
             \x20 POST orders /orders/{id} 201\n\
             \x20   orders: POST /orders/{id}\n\
             \x20     INSERT orders\n\
             \x20     publish order-placed\n\
             \x20 deliver order-placed → billing.charge: failed\n\
             \x20 deliver order-placed → billing.charge attempt 2: handled\n"
        );
        assert_eq!(
            recorded.errors(),
            ["delivery of order-placed to billing.charge failed (attempt 1): card declined"]
        );
        // As an SDK takes it.
        let json: serde_json::Value = serde_json::from_str(&recorded.to_json()).unwrap();
        assert_eq!(json["test_id"], "t1");
        assert_eq!(json["spans"][1]["what"]["type"], "request");
        assert_eq!(json["spans"][1]["what"]["cold_start_nanos"], 20 * MS);
        assert_eq!(json["shape"], recorded.shape());
        assert_eq!(json["errors"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn spans_that_ran_at_once_have_one_shape() {
        let call = |id: u8, service: &str, at: (u64, u64)| {
            of(
                service,
                EDGE_SCOPE,
                vec![span(
                    1,
                    id,
                    1,
                    "GET /",
                    SpanKind::Server,
                    at,
                    vec![
                        string(attr::HTTP_REQUEST_METHOD, "GET"),
                        string(attr::URL_PATH, "/"),
                        int(attr::HTTP_RESPONSE_STATUS_CODE, 200),
                    ],
                )],
            )
        };
        let shape = |spans: Vec<ResourceSpans>| {
            let spans = ExportTraceServiceRequest {
                resource_spans: spans,
            };
            Telemetry::decode("t", &spans.encode_to_vec(), &[], None)
                .unwrap()
                .shape()
        };
        // Two calls at once, whichever started first, then one after both.
        let one = shape(vec![
            call(2, "users", (10, 30)),
            call(3, "catalog", (12, 20)),
            call(4, "audit", (40, 50)),
        ]);
        let other = shape(vec![
            call(2, "users", (12, 30)),
            call(3, "catalog", (10, 20)),
            call(4, "audit", (40, 50)),
        ]);
        assert_eq!(one, other);
        assert_eq!(one, "GET catalog / 200\nGET users / 200\nGET audit / 200\n");
    }

    #[test]
    fn what_went_wrong_is_listed() {
        let mut failed = span(
            1,
            2,
            1,
            "GET /",
            SpanKind::Server,
            (10, 20),
            vec![
                string(attr::HTTP_REQUEST_METHOD, "GET"),
                string(attr::URL_PATH, "/stock"),
                int(attr::HTTP_RESPONSE_STATUS_CODE, 503),
            ],
        );
        failed.status = Some(otlp::Status {
            code: otlp::status::StatusCode::Error as i32,
            message: String::new(),
        });
        // A call between services that started a trace of its own.
        let detached = span(
            1,
            3,
            2,
            "GET /",
            SpanKind::Server,
            (12, 18),
            vec![
                string(attr::HTTP_REQUEST_METHOD, "GET"),
                string(attr::URL_PATH, "/prices"),
                int(attr::HTTP_RESPONSE_STATUS_CODE, 200),
                string(attr::ENCORE_PROPAGATION, "detached"),
            ],
        );
        let spans = ExportTraceServiceRequest {
            resource_spans: vec![
                of("catalog", EDGE_SCOPE, vec![failed]),
                of("pricing", EDGE_SCOPE, vec![detached]),
            ],
        };
        let recorded = Telemetry::decode("t", &spans.encode_to_vec(), &[], None).unwrap();
        let errors = recorded.errors();
        assert_eq!(errors.len(), 2, "{errors:#?}");
        assert_eq!(errors[0], "GET catalog /stock: 503");
        assert_eq!(
            errors[1],
            "catalog called pricing (GET /prices) in a trace of its own: its request's context \
             did not reach the HTTP client, so the call carried no test: what pricing did for \
             it was done on the data the services share"
        );
        // It is listed, and marked where it is in the tree.
        let lost = recorded.lost_context();
        assert_eq!(lost.len(), 1);
        assert_eq!(
            (
                lost[0].caller.as_deref(),
                lost[0].service.as_str(),
                lost[0].of_test
            ),
            (Some("catalog"), "pricing", true)
        );
        let tree = recorded.render();
        assert!(
            tree.contains("GET pricing /prices 200 [the test's context was lost]"),
            "{tree}"
        );
        assert!(
            tree.contains("\nCalls made for this test that did not carry it:\n  catalog called"),
            "{tree}"
        );

        // A call that carried no test and no trace of its request's is in
        // no trace of the test's: the session says which were made while
        // the test ran, and they are listed apart, each kind once.
        let stray = |id: u8| {
            span(
                9,
                id,
                0,
                "POST /",
                SpanKind::Server,
                (14, 15),
                vec![
                    string(attr::HTTP_REQUEST_METHOD, "POST"),
                    string(attr::URL_PATH, "/charge"),
                    int(attr::HTTP_RESPONSE_STATUS_CODE, 200),
                    string(attr::ENCORE_PROPAGATION, "untraced"),
                ],
            )
        };
        let strays = ExportTraceServiceRequest {
            resource_spans: vec![of("billing", EDGE_SCOPE, vec![stray(1), stray(2)])],
        };
        let recorded = recorded.with_strays(&strays.encode_to_vec());
        assert_eq!(recorded.strays.len(), 2);
        let lost = recorded.lost_context();
        assert_eq!(lost.len(), 2, "{lost:#?}");
        assert_eq!(
            (
                lost[1].caller.as_deref(),
                lost[1].service.as_str(),
                lost[1].of_test
            ),
            (None, "billing", false)
        );
        // Not errors of the test's: they may be another's.
        assert_eq!(recorded.errors().len(), 2);
        let tree = recorded.render();
        assert!(
            tree.contains(
                "\nCalls that carried no test while this test ran (this test's, or another's \
                 running beside it):\n  billing was called (POST /charge) with no trace context"
            ),
            "{tree}"
        );
        assert!(recorded.to_json().contains("\"lost_context\":[{"));
    }
}
