//! Flattening a stored trace into what the run's trace inspector shows.
//!
//! The trace store keeps a trace as OTLP spans, grouped by the resource that
//! recorded them. A client that wants to draw one would have to rebuild the
//! span tree across those groups and know the conventions each span's
//! attributes follow — so the daemon does that here and sends a [`RunTrace`]:
//! the spans depth-first, each with its offset, duration, kind, the resource
//! and scope that recorded it, its details as sorted `key = value`
//! attributes, and its events and links.

use std::collections::{HashMap, HashSet};

use encore_telemetry::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
use encore_telemetry::otlp::trace::v1::{Span, span::SpanKind, status::StatusCode};
use encore_telemetry::semconv::attr as semconv;

use crate::daemon::pb::{
    RunLogField, RunSpanKind, RunTrace, RunTraceEvent, RunTraceLink, RunTraceSpan,
};
use crate::daemon::trace::StoredTrace;

/// How much of a value (a query, a header) is sent. The inspector is a
/// terminal pane, not a hex viewer.
const MAX_VALUE: usize = 4096;

/// A stored span, with the resource and scope that recorded it.
struct Recorded<'a> {
    /// The resource's attributes.
    resource: &'a [KeyValue],
    scope: Option<&'a InstrumentationScope>,
    span: &'a Span,
}

/// Builds the inspector's view of a trace from its stored spans. `None` is a
/// trace the store does not have.
pub(crate) fn trace_view(trace_id: &str, trace: Option<StoredTrace>) -> RunTrace {
    let trace = trace.unwrap_or(StoredTrace {
        resource_logs: Vec::new(),
        resource_spans: Vec::new(),
    });
    let spans: Vec<Recorded<'_>> = trace
        .resource_spans
        .iter()
        .flat_map(|resource| {
            let attributes = resource
                .resource
                .as_ref()
                .map_or(&[][..], |r| &r.attributes);
            resource.scope_spans.iter().flat_map(move |scope_spans| {
                scope_spans.spans.iter().map(move |span| Recorded {
                    resource: attributes,
                    scope: scope_spans.scope.as_ref(),
                    span,
                })
            })
        })
        .collect();
    if spans.is_empty() {
        return RunTrace {
            trace_id: trace_id.to_string(),
            spans: Vec::new(),
            error: Some("no trace was recorded for this request".to_string()),
            complete: false,
        };
    }

    // Everything is placed relative to the earliest thing the trace recorded.
    let origin = spans
        .iter()
        .map(|s| s.span.start_time_unix_nano)
        .min()
        .unwrap_or_default();

    // Children by parent span id, each list in start order. A span with no
    // parent is a root; one whose parent isn't in the trace (not received yet,
    // or never sent) is an orphan, shown beside the roots rather than under a
    // span it doesn't belong to.
    let ids: HashMap<&[u8], usize> = spans
        .iter()
        .enumerate()
        .map(|(i, s)| (s.span.span_id.as_slice(), i))
        .collect();
    let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
    let mut top = Vec::new();
    let mut orphans = HashSet::new();
    for (i, recorded) in spans.iter().enumerate() {
        let parent_id = recorded.span.parent_span_id.as_slice();
        if parent_id.iter().all(|&b| b == 0) {
            top.push(i);
            continue;
        }
        match ids.get(parent_id).copied().filter(|&p| p != i) {
            Some(p) => children.entry(p).or_default().push(i),
            None => {
                orphans.insert(i);
                top.push(i);
            }
        }
    }
    let by_start =
        |list: &mut Vec<usize>| list.sort_by_key(|&i| spans[i].span.start_time_unix_nano);
    by_start(&mut top);
    children.values_mut().for_each(by_start);

    // Spans arrive in batches: one may still be on its way while its children
    // are here.
    let complete = orphans.is_empty();

    let mut out = Vec::new();
    // Depth-first, parents before children; an explicit stack so a deep trace
    // can't overflow ours.
    let mut stack: Vec<(usize, u32)> = top.into_iter().rev().map(|i| (i, 0)).collect();
    while let Some((i, depth)) = stack.pop() {
        let recorded = &spans[i];
        let mut row = span_row(recorded, depth, origin);
        if orphans.contains(&i) {
            row.orphan = true;
            let parent = hex(&recorded.span.parent_span_id);
            row.attrs
                .push(attr("parent", format!("{parent}, not received")));
        }
        out.push(row);
        if let Some(kids) = children.get(&i) {
            stack.extend(kids.iter().rev().map(|&k| (k, depth + 1)));
        }
    }

    RunTrace {
        trace_id: trace_id.to_string(),
        spans: out,
        error: None,
        complete,
    }
}

/// `recorded`'s row, named for the service that recorded it.
fn span_row(recorded: &Recorded<'_>, depth: u32, origin: u64) -> RunTraceSpan {
    let span = recorded.span;
    let has = |key: &str| span.attributes.iter().any(|a| a.key == key);
    let outgoing = span.kind == SpanKind::Client as i32;
    let kind = if has(semconv::DB_SYSTEM_NAME) {
        RunSpanKind::Db
    } else if has(semconv::ENCORE_PUBSUB_TOPIC) {
        RunSpanKind::Pubsub
    } else if span.kind == SpanKind::Server as i32 {
        RunSpanKind::Request
    } else if outgoing && has(semconv::ENCORE_ENDPOINT_NAME) {
        RunSpanKind::Rpc
    } else if outgoing && has("http.request.method") {
        RunSpanKind::Http
    } else {
        RunSpanKind::Other
    };
    // A query is named by its summary (`SELECT greetings`); its text is in
    // its details.
    let label = match text_of(&span.attributes, semconv::DB_QUERY_TEXT) {
        Some(query) if span.name.is_empty() => first_line(&query),
        _ => span.name.clone(),
    };
    let failed = span
        .status
        .as_ref()
        .is_some_and(|s| s.code == StatusCode::Error as i32);
    let dur_nanos = span
        .end_time_unix_nano
        .saturating_sub(span.start_time_unix_nano);
    RunTraceSpan {
        kind: kind as i32,
        depth,
        label,
        start_ms: offset_ms(span.start_time_unix_nano, origin),
        dur_ms: dur_nanos as f64 / 1e6,
        error: failed,
        attrs: span_attrs(recorded),
        orphan: false,
        service: text_of(recorded.resource, semconv::SERVICE_NAME).unwrap_or_default(),
        span_kind: span_kind(span.kind).to_string(),
        resource: sorted(recorded.resource),
        scope: recorded.scope.map(scope_label).unwrap_or_default(),
        span_id: hex(&span.span_id),
        events: events(span),
        links: span
            .links
            .iter()
            .map(|link| RunTraceLink {
                trace_id: hex(&link.trace_id),
                span_id: hex(&link.span_id),
                attrs: sorted(&link.attributes),
            })
            .collect(),
    }
}

/// A span's events in time order, each placed from the span's start.
fn events(span: &Span) -> Vec<RunTraceEvent> {
    let mut events: Vec<_> = span.events.iter().collect();
    events.sort_by_key(|e| e.time_unix_nano);
    events
        .into_iter()
        .map(|event| RunTraceEvent {
            offset_ms: offset_ms(event.time_unix_nano, span.start_time_unix_nano),
            name: event.name.clone(),
            attrs: sorted(&event.attributes),
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The OTel span kind's name; empty when unspecified.
fn span_kind(kind: i32) -> &'static str {
    match SpanKind::try_from(kind).unwrap_or(SpanKind::Unspecified) {
        SpanKind::Unspecified => "",
        SpanKind::Internal => "internal",
        SpanKind::Server => "server",
        SpanKind::Client => "client",
        SpanKind::Producer => "producer",
        SpanKind::Consumer => "consumer",
    }
}

/// `name version`, or `name` without a version.
fn scope_label(scope: &InstrumentationScope) -> String {
    match scope.version.as_str() {
        "" => scope.name.clone(),
        version => format!("{} {version}", scope.name),
    }
}

/// The details of a span: what it recorded about itself, sorted by key, and
/// how it ended if not well.
fn span_attrs(recorded: &Recorded<'_>) -> Vec<RunLogField> {
    let span = recorded.span;
    let mut attrs = sorted(&span.attributes);
    if let Some(status) = &span.status
        && status.code == StatusCode::Error as i32
        && !status.message.is_empty()
    {
        attrs.push(attr("error", truncate(&status.message)));
    }
    attrs
}

/// `attributes` as fields, sorted by key.
fn sorted(attributes: &[KeyValue]) -> Vec<RunLogField> {
    let mut fields: Vec<RunLogField> = attributes.iter().map(attr_of).collect();
    fields.sort_by(|a, b| a.key.cmp(&b.key));
    fields
}

fn attr_of(kv: &KeyValue) -> RunLogField {
    attr(
        &kv.key,
        kv.value.as_ref().map(value_text).unwrap_or_default(),
    )
}

/// The attribute `key` as text, if there is one.
fn text_of(attributes: &[KeyValue], key: &str) -> Option<String> {
    attributes
        .iter()
        .find(|a| a.key == key)
        .and_then(|a| a.value.as_ref())
        .map(value_text)
}

/// An attribute's value as the inspector shows it.
fn value_text(value: &AnyValue) -> String {
    use any_value::Value as V;
    match value.value.as_ref() {
        Some(V::StringValue(s)) => truncate(s),
        Some(V::BoolValue(b)) => b.to_string(),
        Some(V::IntValue(i)) => i.to_string(),
        Some(V::DoubleValue(d)) => d.to_string(),
        Some(V::BytesValue(bytes)) => payload(bytes),
        Some(V::ArrayValue(list)) => list
            .values
            .iter()
            .map(value_text)
            .collect::<Vec<_>>()
            .join(", "),
        Some(V::KvlistValue(list)) => list
            .values
            .iter()
            .map(|kv| {
                let value = kv.value.as_ref().map(value_text).unwrap_or_default();
                format!("{}={value}", kv.key)
            })
            .collect::<Vec<_>>()
            .join(", "),
        None => String::new(),
    }
}

fn attr(key: &str, value: String) -> RunLogField {
    RunLogField {
        key: key.to_string(),
        value,
    }
}

fn offset_ms(ts: u64, origin: u64) -> f64 {
    ts.saturating_sub(origin) as f64 / 1e6
}

/// Bytes as text: UTF-8 when they are, a byte count when they aren't.
fn payload(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => truncate(text),
        Err(_) => format!("{} bytes (binary)", bytes.len()),
    }
}

fn truncate(text: &str) -> String {
    if text.len() <= MAX_VALUE {
        return text.to_string();
    }
    let mut end = MAX_VALUE;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… ({} bytes)", &text[..end], text.len())
}

/// The first line of a query, with its whitespace collapsed — a label, not the
/// whole statement.
fn first_line(query: &str) -> String {
    let words: Vec<&str> = query.split_whitespace().collect();
    let line = words.join(" ");
    match line.char_indices().nth(60) {
        Some((cut, _)) => format!("{}…", &line[..cut]),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_telemetry::otlp::common::v1::InstrumentationScope;
    use encore_telemetry::otlp::resource::v1::Resource;
    use encore_telemetry::otlp::trace::v1::{
        ResourceSpans, ScopeSpans, Status, span::Event, span::Link,
    };

    const SECOND: u64 = 1_000_000_000;
    const MS: u64 = 1_000_000;

    fn text(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.to_string(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.to_string())),
            }),
        }
    }

    fn span(id: u8, parent: u8, name: &str, start_ms: u64, dur_ms: u64) -> Span {
        Span {
            span_id: vec![id; 8],
            parent_span_id: vec![parent; 8],
            name: name.to_string(),
            start_time_unix_nano: SECOND + start_ms * MS,
            end_time_unix_nano: SECOND + (start_ms + dur_ms) * MS,
            ..Default::default()
        }
    }

    fn query(id: u8, parent: u8, summary: &str, sql: &str, start_ms: u64, dur_ms: u64) -> Span {
        Span {
            kind: SpanKind::Client as i32,
            attributes: vec![
                text(semconv::DB_SYSTEM_NAME, "postgresql"),
                text(semconv::DB_QUERY_TEXT, sql),
            ],
            ..span(id, parent, summary, start_ms, dur_ms)
        }
    }

    fn recorded_by(service: &str, spans: Vec<Span>) -> ResourceSpans {
        ResourceSpans {
            resource: Some(Resource {
                attributes: vec![
                    text("telemetry.sdk.name", "encore"),
                    text(semconv::SERVICE_NAME, service),
                ],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    /// Spans a gateway named `gateway` recorded.
    fn recorded_by_gateway(gateway: &str, spans: Vec<Span>) -> ResourceSpans {
        let mut recorded = recorded_by(gateway, spans);
        recorded.scope_spans[0].scope = Some(InstrumentationScope {
            name: encore_telemetry::scope::GATEWAY_LEGACY.to_string(),
            version: "0.1.0".to_string(),
            ..Default::default()
        });
        recorded
    }

    #[test]
    fn spans_come_out_depth_first_with_offsets_from_the_start_of_the_trace() {
        let request = Span {
            kind: SpanKind::Server as i32,
            attributes: vec![
                text("http.route", "/orders"),
                text(semconv::ENCORE_ENDPOINT_NAME, "Create"),
            ],
            events: vec![
                Event {
                    name: "exception".to_string(),
                    time_unix_nano: SECOND + 80 * MS,
                    attributes: vec![
                        text("exception.type", "CardError"),
                        text("exception.message", "charge failed"),
                    ],
                    ..Default::default()
                },
                Event {
                    name: "retry".to_string(),
                    time_unix_nano: SECOND + 2 * MS,
                    ..Default::default()
                },
            ],
            links: vec![Link {
                trace_id: vec![0xab; 16],
                span_id: vec![0xcd; 8],
                attributes: vec![text("reason", "batch")],
                ..Default::default()
            }],
            status: Some(Status {
                code: StatusCode::Error as i32,
                message: "insufficient funds".to_string(),
            }),
            ..span(1, 0, "orders.Create", 0, 88)
        };
        // Stored out of order, and by two services.
        let view = trace_view(
            "07",
            Some(StoredTrace {
                resource_logs: Vec::new(),
                resource_spans: vec![
                    recorded_by(
                        "orders",
                        vec![query(3, 1, "ROLLBACK", "ROLLBACK", 53, 1), request],
                    ),
                    recorded_by(
                        "carts",
                        vec![query(2, 1, "SELECT carts", "SELECT *\n  FROM carts", 1, 3)],
                    ),
                ],
            }),
        );
        assert_eq!(view.error, None);
        let rows: Vec<(u32, &str, i32, f64, f64, bool)> = view
            .spans
            .iter()
            .map(|s| {
                (
                    s.depth,
                    s.label.as_str(),
                    s.kind,
                    s.start_ms,
                    s.dur_ms,
                    s.error,
                )
            })
            .collect();
        let (request, db) = (RunSpanKind::Request as i32, RunSpanKind::Db as i32);
        assert_eq!(
            rows,
            [
                (0, "orders.Create", request, 0.0, 88.0, true),
                (1, "SELECT carts", db, 1.0, 3.0, false),
                (1, "ROLLBACK", db, 53.0, 1.0, false),
            ]
        );
        assert_eq!(view.spans[0].span_id, "0101010101010101");
        // Its events and links are in its details, not rows of their own.
        let event = &view.spans[0].events[..];
        assert_eq!(event.len(), 2);
        assert_eq!((event[0].offset_ms, event[0].name.as_str()), (2.0, "retry"));
        assert_eq!(
            (event[1].offset_ms, event[1].name.as_str()),
            (80.0, "exception")
        );
        let fields = |f: &[RunLogField]| -> Vec<(String, String)> {
            f.iter().map(|a| (a.key.clone(), a.value.clone())).collect()
        };
        assert_eq!(
            fields(&event[1].attrs),
            [
                ("exception.message".into(), "charge failed".into()),
                ("exception.type".into(), "CardError".into()),
            ]
        );
        let link = &view.spans[0].links[..];
        assert_eq!(link.len(), 1);
        assert_eq!(
            (link[0].trace_id.as_str(), link[0].span_id.as_str()),
            ("abababababababababababababababab", "cdcdcdcdcdcdcdcd")
        );
        assert_eq!(fields(&link[0].attrs), [("reason".into(), "batch".into())]);
        let attrs = |row: usize| -> Vec<(&str, &str)> {
            view.spans[row]
                .attrs
                .iter()
                .map(|a| (a.key.as_str(), a.value.as_str()))
                .collect()
        };
        assert_eq!(
            attrs(0),
            [
                (semconv::ENCORE_ENDPOINT_NAME, "Create"),
                ("http.route", "/orders"),
                ("error", "insufficient funds"),
            ]
        );
        let resource = |row: usize| -> Vec<(&str, &str)> {
            view.spans[row]
                .resource
                .iter()
                .map(|a| (a.key.as_str(), a.value.as_str()))
                .collect()
        };
        assert_eq!(
            resource(0),
            [
                (semconv::SERVICE_NAME, "orders"),
                ("telemetry.sdk.name", "encore")
            ]
        );
        assert_eq!(resource(1)[0], (semconv::SERVICE_NAME, "carts"));
        let kinds: Vec<&str> = view.spans.iter().map(|s| s.span_kind.as_str()).collect();
        assert_eq!(kinds, ["server", "client", "client"]);
    }

    #[test]
    fn a_gateway_span_no_service_answered_names_the_gateway() {
        let view = trace_view(
            "07",
            Some(StoredTrace {
                resource_logs: Vec::new(),
                resource_spans: vec![recorded_by_gateway(
                    "api",
                    vec![Span {
                        kind: SpanKind::Server as i32,
                        ..span(1, 0, "GET /nope", 0, 1)
                    }],
                )],
            }),
        );
        assert_eq!(view.spans[0].service, "api");
        assert_eq!(view.spans[0].scope, "encore-gateway 0.1.0");
    }

    #[test]
    fn every_span_is_kept_under_its_parent_across_services() {
        let server = |id, parent, name: &str, start, dur| Span {
            kind: SpanKind::Server as i32,
            ..span(id, parent, name, start, dur)
        };
        let client = |id, parent, name: &str, start, dur| Span {
            kind: SpanKind::Client as i32,
            attributes: vec![text("http.request.method", "GET")],
            ..span(id, parent, name, start, dur)
        };
        let select = query(
            7,
            6,
            "SELECT greetings",
            "SELECT message\n  FROM greetings ORDER BY id",
            5,
            1,
        );
        let view = trace_view(
            "07",
            Some(StoredTrace {
                resource_logs: Vec::new(),
                resource_spans: vec![
                    recorded_by(
                        "python",
                        vec![
                            server(5, 11, "GET /", 4, 3),
                            span(6, 5, "load greeting", 5, 2),
                            select,
                        ],
                    ),
                    // The edge span, the call's span, and the requests each
                    // sent upstream: named for the gateway and the service
                    // each was handed to.
                    recorded_by_gateway(
                        "api",
                        vec![
                            server(1, 0, "GET /greetings", 0, 10),
                            client(10, 1, "GET", 0, 9),
                        ],
                    ),
                    recorded_by_gateway(
                        "python",
                        vec![server(4, 3, "GET /", 3, 5), client(11, 4, "GET", 3, 4)],
                    ),
                    recorded_by(
                        "typescript",
                        vec![
                            server(2, 10, "GET /greetings", 1, 8),
                            client(3, 2, "GET", 2, 6),
                        ],
                    ),
                ],
            }),
        );
        let rows: Vec<(u32, &str, &str, bool)> = view
            .spans
            .iter()
            .map(|s| (s.depth, s.label.as_str(), s.service.as_str(), s.orphan))
            .collect();
        assert_eq!(
            rows,
            [
                (0, "GET /greetings", "api", false),
                (1, "GET", "api", false),
                (2, "GET /greetings", "typescript", false),
                (3, "GET", "typescript", false),
                (4, "GET /", "python", false),
                (5, "GET", "python", false),
                (6, "GET /", "python", false),
                (7, "load greeting", "python", false),
                (8, "SELECT greetings", "python", false),
            ]
        );
        // A request sent upstream is no request row of its own.
        let kinds: Vec<i32> = view.spans.iter().map(|s| s.kind).collect();
        assert_eq!(kinds[1], RunSpanKind::Http as i32);
        assert_eq!(kinds[5], RunSpanKind::Http as i32);
        let span_kinds: Vec<&str> = view.spans.iter().map(|s| s.span_kind.as_str()).collect();
        assert_eq!(
            span_kinds,
            [
                "server", "client", "server", "client", "server", "client", "server", "", "client"
            ]
        );
        assert!(view.complete);
        // The query in full is in its details.
        assert!(
            view.spans[8]
                .attrs
                .iter()
                .any(|a| a.key == semconv::DB_QUERY_TEXT && a.value.contains("FROM greetings"))
        );
    }

    #[test]
    fn a_span_whose_parent_has_not_arrived_is_an_orphan() {
        // The caller's spans are still on their way: the hop to `python` names
        // a client span the trace does not have.
        let view = trace_view(
            "07",
            Some(StoredTrace {
                resource_logs: Vec::new(),
                resource_spans: vec![recorded_by(
                    "api",
                    vec![
                        span(1, 0, "GET /greetings", 0, 10),
                        span(4, 3, "GET /", 3, 5),
                        span(5, 4, "GET /", 4, 3),
                    ],
                )],
            }),
        );
        let rows: Vec<(u32, &str, bool)> = view
            .spans
            .iter()
            .map(|s| (s.depth, s.label.as_str(), s.orphan))
            .collect();
        assert_eq!(
            rows,
            [
                (0, "GET /greetings", false),
                (0, "GET /", true),
                (1, "GET /", false),
            ]
        );
        assert!(!view.complete);
        assert_eq!(
            view.spans[1]
                .attrs
                .last()
                .map(|a| (a.key.as_str(), a.value.as_str())),
            Some(("parent", "0303030303030303, not received"))
        );
    }

    #[test]
    fn a_trace_with_nothing_stored_says_so() {
        let view = trace_view("07", None);
        assert!(view.spans.is_empty());
        assert_eq!(
            view.error.as_deref(),
            Some("no trace was recorded for this request")
        );
    }

    #[test]
    fn a_binary_value_is_described_rather_than_dumped() {
        assert_eq!(payload(&[0xff, 0xfe, 0x00]), "3 bytes (binary)");
        let long = "x".repeat(MAX_VALUE + 10);
        assert!(payload(long.as_bytes()).ends_with(&format!("… ({} bytes)", long.len())));
    }
}
