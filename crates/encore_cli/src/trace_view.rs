//! Terminal rendering of stored traces for `encore trace get`.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use encore_telemetry::log_format::{
    CODE_COLUMN_NUMBER, CODE_FILE_PATH, CODE_FUNCTION_NAME, CODE_LINE_NUMBER, EXCEPTION_STACKTRACE,
};
use encore_telemetry::otlp::collector::logs::v1::ExportLogsServiceRequest;
use encore_telemetry::otlp::collector::trace::v1::ExportTraceServiceRequest;
use encore_telemetry::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
use encore_telemetry::otlp::logs::v1::{LogRecord, SeverityNumber};
use encore_telemetry::otlp::trace::v1::{Span, span, status};
use encore_telemetry::scope::RUNTIME;
use encore_telemetry::semconv::{attr::SERVICE_NAME, event::ENCORE_PAYLOAD};

/// A line of the tree: a span, with the resource attributes and
/// instrumentation scope that recorded it, or a log record with its scope.
#[derive(Clone, Copy)]
enum Node<'a> {
    Span(&'a Span, &'a [KeyValue], Option<&'a InstrumentationScope>),
    Log(&'a LogRecord, &'a str),
}

impl Node<'_> {
    /// When the node starts: a span's start, a record's time (else its
    /// observed time).
    fn time(&self) -> u64 {
        match self {
            Node::Span(s, ..) => s.start_time_unix_nano,
            Node::Log(r, _) => log_time(r),
        }
    }
}

/// Renders a parent tree, one span per line: `service name +offset duration
/// status`, the service omitted when absent, then beneath it its `kind:`
/// (omitted when unspecified), `span_id:`, attributes sorted by key, its
/// `resource:` — the resource's attributes sorted by key, then `scope: name
/// version` — its `events:` by time, each `+offset name` from the span's start
/// with its attributes sorted, and its `links:`. Log records sit under
/// their span (under the first root when their span is not in the trace), one
/// per line: `HH:MM:SS.mmm SEVERITY scope event body  {key=value, ...}  at
/// caller` in UTC, scope, event name and caller when present, a stack trace
/// on indented lines after. Children are sorted by start or time; offsets are
/// relative to the trace's earliest start. Unless `include_internal` is set,
/// only the first root can show an Encore runtime span. Runtime logs are hidden
/// except errors and payload events. Visible children and logs move up to their
/// nearest visible ancestor.
pub fn render_tree(
    req: &ExportTraceServiceRequest,
    logs: &ExportLogsServiceRequest,
    include_internal: bool,
) -> String {
    let spans: Vec<Node> = req
        .resource_spans
        .iter()
        .flat_map(|rs| {
            let resource = rs.resource.as_ref().map_or(&[][..], |r| &r.attributes);
            rs.scope_spans.iter().map(move |ss| (ss, resource))
        })
        .flat_map(|(ss, resource)| {
            let scope = ss.scope.as_ref();
            ss.spans.iter().map(move |s| Node::Span(s, resource, scope))
        })
        .collect();
    let records = logs
        .resource_logs
        .iter()
        .flat_map(|rl| &rl.scope_logs)
        .flat_map(|sl| {
            let scope = sl.scope.as_ref().map_or("", |s| s.name.as_str());
            sl.log_records
                .iter()
                .filter(move |r| {
                    include_internal
                        || scope != RUNTIME
                        || r.severity_number >= SeverityNumber::Error as i32
                        || r.severity_text.eq_ignore_ascii_case("error")
                        || r.severity_text.eq_ignore_ascii_case("fatal")
                        || r.event_name == ENCORE_PAYLOAD
                })
                .map(move |r| Node::Log(r, scope))
        });
    let ids: HashSet<&[u8]> = spans
        .iter()
        .filter_map(|n| match n {
            Node::Span(s, ..) => Some(s.span_id.as_slice()),
            Node::Log(..) => None,
        })
        .collect();
    let mut children: HashMap<&[u8], Vec<Node>> = HashMap::new();
    let mut roots = Vec::new();
    for n in &spans {
        let Node::Span(s, ..) = n else { continue };
        if ids.contains(s.parent_span_id.as_slice()) {
            children.entry(&s.parent_span_id).or_default().push(*n);
        } else {
            roots.push(*n);
        }
    }
    let first_root = roots.iter().min_by_key(|n| n.time()).and_then(|n| match n {
        Node::Span(s, ..) => Some(s.span_id.as_slice()),
        Node::Log(..) => None,
    });
    for n in records {
        let Node::Log(r, _) = n else { continue };
        match ids.get(r.span_id.as_slice()).copied().or(first_root) {
            Some(parent) => children.entry(parent).or_default().push(n),
            None => roots.push(n),
        }
    }
    let hidden = |node| {
        !include_internal
            && matches!(node, Node::Span(s, _, Some(scope))
                if scope.name == RUNTIME && Some(s.span_id.as_slice()) != first_root)
    };
    let roots = visible_siblings(roots, &mut children, hidden);

    let origin = spans.iter().map(Node::time).min().unwrap_or(0);
    let mut out = String::new();
    let mut stack: Vec<(Node, usize)> = roots.into_iter().rev().map(|n| (n, 0)).collect();
    while let Some((n, depth)) = stack.pop() {
        let s = match n {
            Node::Span(s, resource, scope) => {
                write_span(&mut out, s, resource, scope, depth, origin);
                s
            }
            Node::Log(r, scope) => {
                write_log(&mut out, r, scope, depth);
                continue;
            }
        };
        if let Some(kids) = children.remove(s.span_id.as_slice()) {
            let kids = visible_siblings(kids, &mut children, hidden);
            stack.extend(kids.into_iter().rev().map(|k| (k, depth + 1)));
        }
    }
    out
}

/// Replace hidden spans with their children, then sort the resulting siblings.
fn visible_siblings<'a>(
    mut nodes: Vec<Node<'a>>,
    children: &mut HashMap<&'a [u8], Vec<Node<'a>>>,
    hidden: impl Fn(Node<'a>) -> bool,
) -> Vec<Node<'a>> {
    if nodes.iter().copied().any(&hidden) {
        let mut pending = std::mem::take(&mut nodes);
        pending.reverse();
        while let Some(node) = pending.pop() {
            match node {
                Node::Span(span, ..) if hidden(node) => {
                    if let Some(kids) = children.remove(span.span_id.as_slice()) {
                        pending.extend(kids.into_iter().rev());
                    }
                }
                _ => nodes.push(node),
            }
        }
    }
    nodes.sort_by_key(Node::time);
    nodes
}

/// The `service.name` among resource attributes; empty when there is none.
fn service_name(resource: &[KeyValue]) -> &str {
    resource
        .iter()
        .find(|kv| kv.key == SERVICE_NAME)
        .and_then(|kv| kv.value.as_ref()?.value.as_ref())
        .map_or("", |v| match v {
            any_value::Value::StringValue(s) => s.as_str(),
            _ => "",
        })
}

/// `name version`, or `name` without a version.
fn scope_label(scope: &InstrumentationScope) -> String {
    match scope.version.as_str() {
        "" => scope.name.clone(),
        version => format!("{} {version}", scope.name),
    }
}

/// `key: value` for each attribute, sorted by key.
fn sorted(attributes: &[KeyValue]) -> Vec<String> {
    let mut kvs: Vec<&KeyValue> = attributes.iter().collect();
    kvs.sort_by(|a, b| a.key.cmp(&b.key));
    kvs.iter()
        .map(|kv| format!("{}: {}", kv.key, value(kv.value.as_ref())))
        .collect()
}

fn log_time(r: &LogRecord) -> u64 {
    if r.time_unix_nano != 0 {
        r.time_unix_nano
    } else {
        r.observed_time_unix_nano
    }
}

/// One line: time, severity, scope, event, body, the attributes other than
/// `exception.stacktrace` and `code.*` sorted by key, then the caller as
/// `at <function> (<file>:<line>:<column>)`. The stack trace follows on
/// indented lines.
fn write_log(out: &mut String, r: &LogRecord, scope: &str, depth: usize) {
    let indent = "  ".repeat(depth);
    let time = chrono::DateTime::from_timestamp_nanos(log_time(r) as i64).format("%H:%M:%S%.3f");
    let severity = match r.severity_text.as_str() {
        "" => severity_name(r.severity_number),
        text => text,
    };
    let mut line = format!("{indent}{time} {severity:<5}");
    if !scope.is_empty() && !crate::daemon::trace::is_encore_scope(scope) {
        let _ = write!(line, " {scope}");
    }
    if !r.event_name.is_empty() {
        let _ = write!(line, " {}", r.event_name);
    }
    let _ = write!(line, " {}", value(r.body.as_ref()));
    let attr = |key: &str| {
        r.attributes
            .iter()
            .find(|kv| kv.key == key)
            .map(|kv| value(kv.value.as_ref()))
    };
    let mut attrs: Vec<&KeyValue> = r
        .attributes
        .iter()
        .filter(|kv| kv.key != EXCEPTION_STACKTRACE && !kv.key.starts_with("code."))
        .collect();
    attrs.sort_by(|a, b| a.key.cmp(&b.key));
    let attrs: Vec<String> = attrs
        .iter()
        .map(|kv| format!("{}={}", kv.key, value(kv.value.as_ref())))
        .collect();
    if !attrs.is_empty() {
        let _ = write!(line, "  {{{}}}", attrs.join(", "));
    }
    let mut location = attr(CODE_FILE_PATH).unwrap_or_default();
    for n in [CODE_LINE_NUMBER, CODE_COLUMN_NUMBER] {
        match attr(n) {
            Some(n) if !location.is_empty() => location = format!("{location}:{n}"),
            _ => break,
        }
    }
    match (attr(CODE_FUNCTION_NAME), location.is_empty()) {
        (Some(function), false) => {
            let _ = write!(line, "  at {function} ({location})");
        }
        (Some(function), true) => {
            let _ = write!(line, "  at {function}");
        }
        (None, false) => {
            let _ = write!(line, "  at {location}");
        }
        (None, true) => {}
    }
    let _ = writeln!(out, "{}", line.trim_end());
    if let Some(stack) = attr(EXCEPTION_STACKTRACE) {
        for frame in stack.lines() {
            let _ = writeln!(out, "{indent}    {}", frame.trim_end());
        }
    }
}

/// The short name of an OTel severity number; `-` when unspecified.
fn severity_name(n: i32) -> &'static str {
    match n {
        1..=4 => "TRACE",
        5..=8 => "DEBUG",
        9..=12 => "INFO",
        13..=16 => "WARN",
        17..=20 => "ERROR",
        21..=24 => "FATAL",
        _ => "-",
    }
}

fn write_span(
    out: &mut String,
    s: &Span,
    resource: &[KeyValue],
    scope: Option<&InstrumentationScope>,
    depth: usize,
    origin: u64,
) {
    let indent = "  ".repeat(depth);
    let kind = match span::SpanKind::try_from(s.kind).unwrap_or(span::SpanKind::Unspecified) {
        span::SpanKind::Unspecified => "",
        span::SpanKind::Internal => "internal",
        span::SpanKind::Server => "server",
        span::SpanKind::Client => "client",
        span::SpanKind::Producer => "producer",
        span::SpanKind::Consumer => "consumer",
    };
    let offset = ms(s.start_time_unix_nano.saturating_sub(origin));
    let duration = ms(s.end_time_unix_nano.saturating_sub(s.start_time_unix_nano));
    let status = match &s.status {
        Some(st) if st.code == status::StatusCode::Error as i32 && !st.message.is_empty() => {
            format!("error: {}", st.message)
        }
        Some(st) if st.code == status::StatusCode::Error as i32 => "error".to_string(),
        Some(st) if st.code == status::StatusCode::Ok as i32 => "ok".to_string(),
        _ => "unset".to_string(),
    };
    let title: Vec<&str> = [service_name(resource), s.name.as_str()]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect();
    let _ = writeln!(
        out,
        "{indent}{} +{offset} {duration} {status}",
        title.join(" ")
    );
    if !kind.is_empty() {
        let _ = writeln!(out, "{indent}    kind: {kind}");
    }
    let _ = writeln!(out, "{indent}    span_id: {}", hex(&s.span_id));
    for kv in sorted(&s.attributes) {
        let _ = writeln!(out, "{indent}    {kv}");
    }
    let scope = scope.filter(|s| !s.name.is_empty());
    if !resource.is_empty() || scope.is_some() {
        let _ = writeln!(out, "{indent}    resource:");
        for kv in sorted(resource) {
            let _ = writeln!(out, "{indent}      {kv}");
        }
        if let Some(scope) = scope {
            let _ = writeln!(out, "{indent}      scope: {}", scope_label(scope));
        }
    }
    if !s.events.is_empty() {
        let mut events: Vec<&span::Event> = s.events.iter().collect();
        events.sort_by_key(|e| e.time_unix_nano);
        let _ = writeln!(out, "{indent}    events:");
        for e in events {
            let at = ms(e.time_unix_nano.saturating_sub(s.start_time_unix_nano));
            let _ = writeln!(out, "{indent}      +{at} {}", e.name);
            for kv in sorted(&e.attributes) {
                let _ = writeln!(out, "{indent}        {kv}");
            }
        }
    }
    if !s.links.is_empty() {
        let _ = writeln!(out, "{indent}    links:");
        for l in &s.links {
            let _ = writeln!(
                out,
                "{indent}      trace_id: {} span_id: {}",
                hex(&l.trace_id),
                hex(&l.span_id)
            );
            for kv in sorted(&l.attributes) {
                let _ = writeln!(out, "{indent}        {kv}");
            }
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn ms(nanos: u64) -> String {
    format!("{:.2}ms", nanos as f64 / 1e6)
}

fn value(v: Option<&AnyValue>) -> String {
    use any_value::Value as V;
    match v.and_then(|v| v.value.as_ref()) {
        None => String::new(),
        Some(V::StringValue(s)) => s.clone(),
        Some(V::BoolValue(b)) => b.to_string(),
        Some(V::IntValue(i)) => i.to_string(),
        Some(V::DoubleValue(d)) => d.to_string(),
        Some(V::BytesValue(b)) => hex(b),
        Some(V::ArrayValue(a)) => format!(
            "[{}]",
            a.values
                .iter()
                .map(|v| value(Some(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Some(V::KvlistValue(kvs)) => format!(
            "{{{}}}",
            kvs.values
                .iter()
                .map(|kv| format!("{}: {}", kv.key, value(kv.value.as_ref())))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_telemetry::otlp::common::v1::InstrumentationScope;
    use encore_telemetry::otlp::common::v1::KeyValue;
    use encore_telemetry::otlp::logs::v1::{ResourceLogs, ScopeLogs};
    use encore_telemetry::otlp::resource::v1::Resource;
    use encore_telemetry::otlp::trace::v1::{ResourceSpans, ScopeSpans, Status};

    fn span(id: u8, parent: u8, name: &str, kind: span::SpanKind, start: u64, end: u64) -> Span {
        Span {
            trace_id: vec![1; 16],
            span_id: vec![id; 8],
            parent_span_id: if parent == 0 {
                Vec::new()
            } else {
                vec![parent; 8]
            },
            name: name.into(),
            kind: kind as i32,
            start_time_unix_nano: start,
            end_time_unix_nano: end,
            ..Default::default()
        }
    }

    fn text(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.into())),
            }),
        }
    }

    fn request(spans: Vec<Span>) -> ExportTraceServiceRequest {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    #[test]
    fn renders_parent_tree_sorted_by_start() {
        use span::SpanKind::*;
        let mut root = span(1, 9, "POST /users", Server, 1_000_000, 11_000_000);
        root.attributes.push(KeyValue {
            key: "http.response.status_code".into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::IntValue(500)),
            }),
        });
        root.attributes.push(text("http.request.method", "POST"));
        root.status = Some(Status {
            code: status::StatusCode::Error as i32,
            message: "boom".into(),
        });
        let late = span(3, 1, "INSERT users", Client, 5_000_000, 6_000_000);
        let early = span(2, 1, "create user", Internal, 2_000_000, 4_000_000);
        let nested = span(4, 2, "SELECT 1", Client, 2_500_000, 3_000_000);

        let out = render_tree(
            &request(vec![late, root, nested, early]),
            &Default::default(),
            false,
        );
        assert_eq!(
            out,
            "POST /users +0.00ms 10.00ms error: boom\n\
             \x20   kind: server\n\
             \x20   span_id: 0101010101010101\n\
             \x20   http.request.method: POST\n\
             \x20   http.response.status_code: 500\n\
             \x20 create user +1.00ms 2.00ms unset\n\
             \x20     kind: internal\n\
             \x20     span_id: 0202020202020202\n\
             \x20   SELECT 1 +1.50ms 0.50ms unset\n\
             \x20       kind: client\n\
             \x20       span_id: 0404040404040404\n\
             \x20 INSERT users +4.00ms 1.00ms unset\n\
             \x20     kind: client\n\
             \x20     span_id: 0303030303030303\n"
        );
    }

    fn scoped(name: &str, spans: Vec<Span>) -> ScopeSpans {
        ScopeSpans {
            scope: Some(InstrumentationScope {
                name: name.into(),
                ..Default::default()
            }),
            spans,
            ..Default::default()
        }
    }

    #[test]
    fn hides_runtime_spans_after_the_first_root_without_losing_children_or_logs() {
        use span::SpanKind::*;
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![
                    scoped(
                        "encore.runtime",
                        vec![
                            span(5, 0, "later runtime root", Internal, 5_000_000, 6_000_000),
                            span(2, 1, "runtime proxy", Client, 1_000_000, 8_000_000),
                            span(1, 0, "gateway root", Server, 0, 10_000_000),
                        ],
                    ),
                    scoped(
                        "encore.sdk",
                        vec![
                            span(3, 2, "handler", Server, 4_000_000, 7_000_000),
                            span(4, 1, "sdk operation", Client, 2_000_000, 3_000_000),
                        ],
                    ),
                ],
                ..Default::default()
            }],
        };
        let mut payload = record(2, 2_500_000, 0, "request payload");
        payload.event_name = "encore.payload".into();
        let mut text_error = record(2, 2_800_000, 0, "text-only runtime error");
        text_error.severity_text = "Error".into();
        let logs = logs(vec![
            ("", vec![record(2, 3_000_000, 9, "proxy log")]),
            (
                "encore.runtime",
                vec![
                    record(1, 500_000, 9, "runtime diagnostic"),
                    record(2, 2_600_000, 17, "runtime error"),
                    record(2, 2_700_000, 21, "runtime fatal"),
                    text_error,
                    payload,
                ],
            ),
        ]);
        let full = render_tree(&req, &logs, true);
        assert!(full.contains("runtime diagnostic"), "{full}");
        assert!(full.contains("\n  runtime proxy +1.00ms"), "{full}");
        assert!(full.contains("\n    handler +4.00ms"), "{full}");
        assert!(full.contains("\nlater runtime root +5.00ms"), "{full}");

        let out = render_tree(&req, &logs, false);
        assert!(!out.contains("runtime proxy"), "{out}");
        assert!(!out.contains("later runtime root"), "{out}");
        assert!(!out.contains("runtime diagnostic"), "{out}");
        assert!(
            out.contains("\n  00:00:00.002 -     encore.payload request payload"),
            "{out}"
        );
        assert!(
            out.contains("\n  00:00:00.002 ERROR runtime error"),
            "{out}"
        );
        assert!(
            out.contains("\n  00:00:00.002 FATAL runtime fatal"),
            "{out}"
        );
        assert!(
            out.contains("\n  00:00:00.002 Error text-only runtime error"),
            "{out}"
        );
        let lines: Vec<_> = out
            .lines()
            .filter(|line| line.ends_with(" unset") || line.contains("proxy log"))
            .collect();
        assert_eq!(
            lines,
            [
                "gateway root +0.00ms 10.00ms unset",
                "  sdk operation +2.00ms 1.00ms unset",
                "  00:00:00.003 INFO  proxy log",
                "  handler +4.00ms 3.00ms unset",
            ],
        );
    }

    #[test]
    fn prints_each_spans_scope_under_it() {
        use span::SpanKind::*;
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![
                    scoped("lib", vec![span(1, 0, "GET /", Server, 0, 10)]),
                    scoped("encore", vec![span(2, 1, "SELECT 1", Client, 0, 10)]),
                ],
                ..Default::default()
            }],
        };
        assert_eq!(
            render_tree(&req, &Default::default(), false),
            "GET / +0.00ms 0.00ms unset\n\
             \x20   kind: server\n\
             \x20   span_id: 0101010101010101\n\
             \x20   resource:\n\
             \x20     scope: lib\n\
             \x20 SELECT 1 +0.00ms 0.00ms unset\n\
             \x20     kind: client\n\
             \x20     span_id: 0202020202020202\n\
             \x20     resource:\n\
             \x20       scope: encore\n"
        );
    }

    #[test]
    fn prints_spans_by_their_service_with_their_resource() {
        use span::SpanKind::*;
        let recorded = |attrs: Vec<KeyValue>, scope: &str, version: &str, spans| ResourceSpans {
            resource: Some(Resource {
                attributes: attrs,
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: Some(InstrumentationScope {
                    name: scope.into(),
                    version: version.into(),
                    ..Default::default()
                }),
                spans,
                ..Default::default()
            }],
            ..Default::default()
        };
        let api = || {
            vec![
                text("telemetry.sdk.name", "encore"),
                text("service.name", "api"),
                text("host.name", "box"),
            ]
        };
        let mut handler = span(3, 2, "GET /greetings", Server, 2_000_000, 8_000_000);
        handler.attributes = vec![
            text("url.path", "/greetings"),
            text("http.route", "/greetings"),
        ];
        let req = ExportTraceServiceRequest {
            resource_spans: vec![
                recorded(
                    api(),
                    "encore-gateway",
                    "0.1.0",
                    vec![span(1, 0, "GET /greetings", Server, 0, 10_000_000)],
                ),
                recorded(
                    vec![text("service.name", "typescript")],
                    "encore",
                    "",
                    vec![handler],
                ),
                recorded(
                    api(),
                    "encore-gateway",
                    "0.1.0",
                    vec![span(2, 1, "GET", Client, 1_000_000, 9_000_000)],
                ),
            ],
        };
        assert_eq!(
            render_tree(&req, &Default::default(), false),
            "api GET /greetings +0.00ms 10.00ms unset\n\
             \x20   kind: server\n\
             \x20   span_id: 0101010101010101\n\
             \x20   resource:\n\
             \x20     host.name: box\n\
             \x20     service.name: api\n\
             \x20     telemetry.sdk.name: encore\n\
             \x20     scope: encore-gateway 0.1.0\n\
             \x20 api GET +1.00ms 8.00ms unset\n\
             \x20     kind: client\n\
             \x20     span_id: 0202020202020202\n\
             \x20     resource:\n\
             \x20       host.name: box\n\
             \x20       service.name: api\n\
             \x20       telemetry.sdk.name: encore\n\
             \x20       scope: encore-gateway 0.1.0\n\
             \x20   typescript GET /greetings +2.00ms 6.00ms unset\n\
             \x20       kind: server\n\
             \x20       span_id: 0303030303030303\n\
             \x20       http.route: /greetings\n\
             \x20       url.path: /greetings\n\
             \x20       resource:\n\
             \x20         service.name: typescript\n\
             \x20         scope: encore\n"
        );
    }

    #[test]
    fn orphans_render_as_roots() {
        use span::SpanKind::*;
        let out = render_tree(
            &request(vec![
                span(2, 7, "b", Internal, 20, 30),
                span(1, 0, "a", Unspecified, 10, 30),
            ]),
            &Default::default(),
            false,
        );
        assert_eq!(
            out,
            "a +0.00ms 0.00ms unset\n\
             \x20   span_id: 0101010101010101\n\
             b +0.00ms 0.00ms unset\n\
             \x20   kind: internal\n\
             \x20   span_id: 0202020202020202\n"
        );
    }

    #[test]
    fn prints_a_spans_events_and_links_under_it() {
        let mut s = span(1, 0, "charge", span::SpanKind::Server, 1_000_000, 9_000_000);
        s.events = vec![
            span::Event {
                time_unix_nano: 4_000_000,
                name: "exception".into(),
                attributes: vec![
                    text("exception.type", "CardError"),
                    text("exception.message", "declined"),
                ],
                ..Default::default()
            },
            span::Event {
                time_unix_nano: 2_500_000,
                name: "retry".into(),
                ..Default::default()
            },
        ];
        s.links = vec![span::Link {
            trace_id: vec![0xab; 16],
            span_id: vec![0xcd; 8],
            attributes: vec![text("reason", "batch")],
            ..Default::default()
        }];
        assert_eq!(
            render_tree(&request(vec![s]), &Default::default(), false),
            "charge +0.00ms 8.00ms unset\n\
             \x20   kind: server\n\
             \x20   span_id: 0101010101010101\n\
             \x20   events:\n\
             \x20     +1.50ms retry\n\
             \x20     +3.00ms exception\n\
             \x20       exception.message: declined\n\
             \x20       exception.type: CardError\n\
             \x20   links:\n\
             \x20     trace_id: abababababababababababababababab span_id: cdcdcdcdcdcdcdcd\n\
             \x20       reason: batch\n"
        );
    }

    fn record(span: u8, time: u64, severity: i32, body: &str) -> LogRecord {
        LogRecord {
            trace_id: vec![1; 16],
            span_id: if span == 0 { vec![] } else { vec![span; 8] },
            time_unix_nano: time,
            severity_number: severity,
            body: Some(AnyValue {
                value: Some(any_value::Value::StringValue(body.into())),
            }),
            ..Default::default()
        }
    }

    fn logs(scopes: Vec<(&str, Vec<LogRecord>)>) -> ExportLogsServiceRequest {
        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: scopes
                    .into_iter()
                    .map(|(name, log_records)| ScopeLogs {
                        scope: Some(InstrumentationScope {
                            name: name.into(),
                            ..Default::default()
                        }),
                        log_records,
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
        }
    }

    #[test]
    fn interleaves_log_records_under_their_span() {
        use span::SpanKind::*;
        // 2023-11-14T22:13:20Z.
        const T: u64 = 1_700_000_000_000_000_000;
        let ms = |n: u64| T + n * 1_000_000;
        let req = request(vec![
            span(1, 0, "POST /users", Server, ms(0), ms(10)),
            span(2, 1, "INSERT users", Client, ms(4), ms(6)),
        ]);
        let mut with_attrs = record(1, ms(2), 9, "creating user");
        with_attrs.attributes.push(text("user", "grace"));
        with_attrs.attributes.push(text("id", "7"));
        let logs = logs(vec![
            (
                "encore.sdk",
                vec![
                    with_attrs,
                    record(2, ms(5), 5, "query"),
                    record(1, ms(8), 17, "done"),
                    record(0, ms(9), 13, "no span"),
                ],
            ),
            ("lib", vec![record(9, ms(1), 0, "unknown span")]),
        ]);
        assert_eq!(
            render_tree(&req, &logs, false),
            "POST /users +0.00ms 10.00ms unset\n\
             \x20   kind: server\n\
             \x20   span_id: 0101010101010101\n\
             \x20 22:13:20.001 -     lib unknown span\n\
             \x20 22:13:20.002 INFO  creating user  {id=7, user=grace}\n\
             \x20 INSERT users +4.00ms 2.00ms unset\n\
             \x20     kind: client\n\
             \x20     span_id: 0202020202020202\n\
             \x20   22:13:20.005 DEBUG query\n\
             \x20 22:13:20.008 ERROR done\n\
             \x20 22:13:20.009 WARN  no span\n"
        );
    }

    fn printed(line: &[u8]) -> LogRecord {
        use encore_log_collector::{Entry, log_record};
        use encore_log_files::Stream;
        let at = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(1);
        log_record(&Entry::from_line("billing", Stream::Stderr, at, line))
    }

    #[test]
    fn an_encore_record_shows_its_caller_and_stack() {
        let line = br#"{"time":"1970-01-01T00:00:00.001Z","level":"error","message":"charge failed","exception.type":"CardError","exception.message":"card declined","exception.stacktrace":"Traceback:\n  File \"billing.py\", line 12\nCardError","code.function.name":"billing.charge","code.file.path":"billing.py","code.line.number":12,"n":1}"#;
        let logs = logs(vec![("encore", vec![printed(line)])]);
        assert_eq!(
            render_tree(&request(vec![]), &logs, false),
            "00:00:00.001 ERROR charge failed  \
             {exception.message=card declined, exception.type=CardError, n=1}  \
             at billing.charge (billing.py:12)\n\
             \x20   Traceback:\n\
             \x20     File \"billing.py\", line 12\n\
             \x20   CardError\n"
        );
    }

    #[test]
    fn a_printed_line_shows_without_a_level() {
        let encore = printed(br#"{"level":"info","message":"hi"}"#);
        let raw = printed(b"panic: boom");
        let logs = logs(vec![("", vec![encore, raw])]);
        let out = render_tree(&request(vec![]), &logs, false);
        assert_eq!(
            out,
            "00:00:00.001 INFO  hi\n00:00:00.001 -     panic: boom\n"
        );
    }

    #[test]
    fn log_records_without_spans_render_at_the_top() {
        let logs = logs(vec![("encore", vec![record(0, 1_000_000, 9, "alone")])]);
        assert_eq!(
            render_tree(&request(vec![]), &logs, false),
            "00:00:00.001 INFO  alone\n"
        );
    }
}
