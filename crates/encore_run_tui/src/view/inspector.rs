//! The trace inspector: one request, taken apart.
//!
//! Opened on the selected request. It shows the request's outcome, its trace as
//! a span waterfall when the run recorded one, and the selected span's details
//! — the query it ran, the payloads it carried, the error it ended with. A
//! request with no trace still shows what the feed knows about it.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use encore_run_model::{Entry, Ev, Level, human_ms};

use super::{fit, rule, tree, truncate};
use crate::app::{Inspector, Model, TraceState, View};
use crate::event::{SpanView, TraceView};
use crate::theme;

/// The width of the span-name column.
const NAME: usize = 44;
/// The width of the duration column.
const DURATION: usize = 9;

pub(super) fn render(frame: &mut Frame, model: &Model, area: Rect) {
    let View::Inspector(inspector) = &model.view else {
        return;
    };
    let Some(entry) = model.inspected() else {
        let gone = Line::from(Span::styled(
            "  This request has scrolled out of the feed.",
            theme::dim(),
        ));
        frame.render_widget(Paragraph::new(gone), area);
        return;
    };
    let width = area.width as usize;
    let mut lines = vec![title(model, entry), Line::default()];
    match &inspector.trace {
        TraceState::Loaded(trace) if !trace.spans.is_empty() => {
            lines.extend(waterfall(trace, inspector, width));
            lines.push(rule(width));
            if let Some(span) = trace.spans.get(inspector.selected) {
                lines.extend(span_detail(span, width));
            }
        }
        state => {
            let why = match state {
                TraceState::Loading => "  loading trace…".to_string(),
                TraceState::Untraced => "  This request has no trace ID.".to_string(),
                TraceState::Loaded(trace) => format!(
                    "  {} — press ⏎ to retry.",
                    trace.error.as_deref().unwrap_or("trace is empty")
                ),
            };
            lines.push(Line::from(Span::styled(why, theme::dim())));
            lines.push(Line::default());
            lines.extend(known_rows(model, entry));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// The request in one line: what it was, how it went, where and when.
fn title(model: &Model, entry: &Entry) -> Line<'static> {
    let Some(req) = entry.request() else {
        return Line::default();
    };
    let mut spans = vec![
        Span::styled(format!("{} ", req.tag()), theme::bold(theme::WHITE)),
        Span::styled(format!("{}  ", req.path), theme::bold(theme::WHITE)),
    ];
    match entry.request_end() {
        Some(end) => {
            let failed = end.level() == Level::Error;
            spans.push(Span::styled(
                format!("{}{}  ", if failed { "✗ " } else { "" }, end.status),
                theme::bold(theme::status_color(end.status)),
            ));
            spans.push(Span::styled(
                format!("{}  ", human_ms(end.dur_ms)),
                theme::ink(),
            ));
            if end.held_ms > 0 {
                spans.push(Span::styled(
                    format!("cold start {}  ", human_ms(end.held_ms)),
                    theme::fg(theme::WARN),
                ));
            }
        }
        None => spans.push(Span::styled("◍ in flight  ", theme::fg(theme::WARN))),
    }
    spans.push(Span::styled(format!("{}  ", req.svc), theme::dim()));
    spans.push(Span::styled(
        format!("{}  ", model.time.hms_millis(entry.ts)),
        theme::faint(),
    ));
    if !req.trace.is_empty() {
        spans.push(Span::styled(format!("trace {}", req.trace), theme::faint()));
    }
    Line::from(spans)
}

/// The spans as a tree on the left and a timeline on the right.
fn waterfall(trace: &TraceView, inspector: &Inspector, width: usize) -> Vec<Line<'static>> {
    let timeline = width.saturating_sub(1 + NAME + 2 + DURATION).max(10);
    let total = trace
        .spans
        .iter()
        .map(|s| s.start_ms + s.dur_ms)
        .fold(0.0_f64, f64::max)
        .max(0.001);

    // The ruler: the start, the end, and three marks between.
    let mut ruler = vec![' '; timeline];
    for i in 0..=4 {
        let label = human_ms((total * i as f64 / 4.0).round() as u64);
        let at = ((timeline - 1) * i / 4).min(timeline.saturating_sub(label.len()));
        for (j, c) in label.chars().enumerate() {
            if let Some(cell) = ruler.get_mut(at + j) {
                *cell = c;
            }
        }
    }
    let mut lines = vec![Line::from(vec![
        Span::styled(fit(" SPAN", 1 + NAME + 2), theme::faint()),
        Span::styled(ruler.into_iter().collect::<String>(), theme::faint()),
    ])];

    // Roots and orphans stand at the margin, an orphan marked; the tree is
    // drawn for what is under each, without the margin's own column.
    let depths: Vec<usize> = trace.spans.iter().map(|s| s.depth as usize).collect();
    let branches = tree(&depths);
    let colors = bar_colors(trace);
    for (i, span) in trace.spans.iter().enumerate() {
        let selected = i == inspector.selected;
        let tree = match span.depth {
            0 if span.orphan => "⋯ ".to_string(),
            0 => String::new(),
            _ => branches[i].chars().skip(2).collect(),
        };
        // A span is named by its service; a failed one is marked.
        let mark = if span.error { "✗ " } else { "" };
        let head = prefix(span);
        let room = NAME.saturating_sub(tree.chars().count() + mark.chars().count());
        let head = truncate(&head, room.saturating_sub(8));
        let label = truncate(&span.label, room.saturating_sub(head.chars().count()));
        let pad = room.saturating_sub(head.chars().count() + label.chars().count());
        let label_color = match (selected, span.error) {
            (true, _) => theme::WHITE,
            (false, true) => theme::CRIT,
            (false, false) => theme::INK,
        };
        let duration = if span.dur_ms == 0.0 {
            // A point in time: say when.
            format!("@{}", fine_ms(span.start_ms))
        } else {
            fine_ms(span.dur_ms)
        };
        let line = Line::from(vec![
            Span::styled(if selected { "▌" } else { " " }, theme::accent()),
            Span::styled(tree, theme::line()),
            Span::styled(mark, theme::fg(theme::CRIT)),
            Span::styled(head, theme::dim()),
            Span::styled(
                label,
                if span.depth == 0 {
                    theme::bold(label_color)
                } else {
                    theme::fg(label_color)
                },
            ),
            Span::raw(" ".repeat(pad + 2)),
            Span::styled(lane(span, total, timeline), theme::fg(colors[i])),
            Span::styled(
                format!("{duration:>DURATION$}"),
                theme::fg(if selected { theme::WHITE } else { theme::INK }),
            ),
        ]);
        lines.push(if selected {
            line.style(Style::default().bg(theme::SELECTED_BG))
        } else {
            line
        });
    }
    lines
}

/// `service `; empty without one.
fn prefix(span: &SpanView) -> String {
    match span.service.as_str() {
        "" => String::new(),
        service => format!("{service} "),
    }
}

/// Each span's bar color: its service's, services colored in order of first
/// appearance; dim without one.
fn bar_colors(trace: &TraceView) -> Vec<Color> {
    let mut seen: Vec<&str> = Vec::new();
    (trace.spans.iter())
        .map(|span| {
            if span.service.is_empty() {
                return theme::DIM;
            }
            let i = match seen.iter().position(|s| *s == span.service) {
                Some(i) => i,
                None => {
                    seen.push(&span.service);
                    seen.len() - 1
                }
            };
            theme::SERVICES[i % theme::SERVICES.len()]
        })
        .collect()
}

/// A span's place on the timeline: blank up to where it starts, a bar for as
/// long as it ran. A point event is a single mark.
fn lane(span: &SpanView, total_ms: f64, width: usize) -> String {
    let cell = |ms: f64| ((ms / total_ms) * width as f64).round() as usize;
    let start = cell(span.start_ms).min(width.saturating_sub(1));
    if span.dur_ms == 0.0 {
        return format!(
            "{}{}{}",
            " ".repeat(start),
            "◆",
            " ".repeat(width - start - 1)
        );
    }
    let len = cell(span.dur_ms).clamp(1, width - start);
    let fill = if span.depth == 0 { "━" } else { "█" };
    format!(
        "{}{}{}",
        " ".repeat(start),
        fill.repeat(len),
        " ".repeat(width - start - len)
    )
}

/// A span duration with the precision a waterfall wants: `3.1ms`, `88ms`, `1.24s`.
fn fine_ms(ms: f64) -> String {
    if ms < 10.0 {
        format!("{ms:.1}ms")
    } else {
        human_ms(ms.round() as u64)
    }
}

/// The selected span's details: its service and name; its service, kind,
/// duration, start and span id; one `key  value` per attribute, a multi-line
/// value continuing under its first line; the resource that recorded it and
/// its instrumentation scope; then its events and links, when it has any.
fn span_detail(span: &SpanView, width: usize) -> Vec<Line<'static>> {
    let mut title = vec![
        Span::styled(format!(" {}", prefix(span)), theme::dim()),
        Span::styled(span.label.clone(), theme::bold(theme::WHITE)),
    ];
    if span.error {
        title.push(Span::styled("  ✗ failed", theme::fg(theme::CRIT)));
    }
    let mut lines = vec![Line::from(title)];
    let fields: Vec<(String, String)> = [
        ("service", span.service.clone()),
        ("kind", span.span_kind.clone()),
        ("duration", fine_ms(span.dur_ms)),
        ("start", format!("+{}", fine_ms(span.start_ms))),
        ("span id", span.span_id.clone()),
    ]
    .into_iter()
    .filter(|(_, v)| !v.is_empty())
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    lines.extend(key_values(&fields, width, 3));
    let header = |name: &str| Line::from(Span::styled(format!(" {name}"), theme::dim()));
    if !span.attrs.is_empty() {
        lines.push(header("attributes"));
        lines.extend(key_values(&span.attrs, width, 3));
    }
    if !span.resource.is_empty() {
        lines.push(header("resource"));
        lines.extend(key_values(&span.resource, width, 3));
    }
    if !span.scope.is_empty() {
        lines.push(Line::from(vec![
            Span::styled(" scope  ", theme::dim()),
            Span::styled(span.scope.clone(), theme::ink()),
        ]));
    }
    if !span.events.is_empty() {
        lines.push(header("events"));
        for event in &span.events {
            let style = if event.name == "exception" {
                theme::fg(theme::CRIT)
            } else {
                theme::ink()
            };
            lines.push(Line::from(vec![
                Span::styled(format!("   +{} ", fine_ms(event.offset_ms)), theme::dim()),
                Span::styled(event.name.clone(), style),
            ]));
            lines.extend(key_values(&event.attrs, width, 5));
        }
    }
    if !span.links.is_empty() {
        lines.push(header("links"));
        for link in &span.links {
            lines.push(Line::from(vec![
                Span::styled("   trace ", theme::dim()),
                Span::styled(link.trace_id.clone(), theme::ink()),
                Span::styled(" span ", theme::dim()),
                Span::styled(link.span_id.clone(), theme::ink()),
            ]));
            lines.extend(key_values(&link.attrs, width, 5));
        }
    }
    lines
}

/// One `key  value` line per pair, `indent` in, keys aligned, a multi-line
/// value continuing under its first line. An `error` is in red.
fn key_values(pairs: &[(String, String)], width: usize, indent: usize) -> Vec<Line<'static>> {
    let key_width = pairs
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let room = width.saturating_sub(indent + key_width + 2).max(20);
    let mut lines = Vec::new();
    for (key, value) in pairs {
        let style = if key == "error" {
            theme::fg(theme::CRIT)
        } else {
            theme::ink()
        };
        let mut first = true;
        for text in value.lines() {
            let key = if first { key.as_str() } else { "" };
            first = false;
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{}{}  ", " ".repeat(indent), fit(key, key_width)),
                    theme::dim(),
                ),
                Span::styled(truncate(text, room), style),
            ]));
        }
    }
    lines
}

/// What the feed knows about the request, for when there is no trace: the same
/// rows that hang under it there.
fn known_rows(model: &Model, entry: &Entry) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    for row in &entry.rows {
        let indent = "  ".repeat(row.depth() as usize);
        let stamp = Span::styled(
            format!("  {} {indent}", model.time.hms_millis(row.rec.ts)),
            theme::faint(),
        );
        let rest = match &row.rec.ev {
            Ev::Log(log) => {
                let mut spans = vec![
                    Span::styled(
                        fit(log.level.label(), 6),
                        theme::fg(theme::level_color(log.level)),
                    ),
                    Span::styled(format!("{}  ", log.svc), theme::dim()),
                    Span::styled(log.msg.clone(), theme::ink()),
                ];
                for (k, v) in &log.fields {
                    spans.push(Span::styled(format!(" {k}={v}"), theme::faint()));
                }
                spans
            }
            Ev::Output(out) => vec![Span::styled(out.line.clone(), theme::dim())],
            Ev::CallStart(call) => {
                let outcome = match row.end.as_ref().map(|e| &e.ev) {
                    Some(Ev::CallEnd { end, .. }) => {
                        format!("  {} {}", end.status, human_ms(end.dur_ms))
                    }
                    _ => "  in flight".to_string(),
                };
                vec![
                    Span::styled("CALL  ", theme::accent()),
                    Span::styled(
                        format!("{}  {} {}", call.svc, call.tag(), call.path),
                        theme::ink(),
                    ),
                    Span::styled(outcome, theme::dim()),
                ]
            }
            _ => continue,
        };
        let mut spans = vec![stamp];
        spans.extend(rest);
        lines.push(Line::from(spans));
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No logs recorded for this request.",
            theme::faint(),
        )));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::*;
    use crate::event::*;
    use crate::view::tests::rows;
    use crossterm::event::KeyCode;
    use encore_run_model::TimeFmt;

    fn view(model: &mut Model, height: u16) -> Vec<String> {
        rows(model, 110, height + 2)[..usize::from(height)].to_vec()
    }

    /// A model with one failed request, its inspector open.
    fn inspecting() -> Model {
        let mut m = Model::new(TimeFmt::utc());
        m.apply(at(204, start(1, "POST", "/orders", "orders")));
        m.apply(at(
            206,
            RunEvent::Log(LogLine {
                service: "orders".into(),
                level: LogLevel::Info,
                message: "creating order".into(),
                fields: vec![("user".into(), "55".into())],
                trace_id: String::new(),
                span_id: format!("{:016x}", 1),
                logger: String::new(),
            }),
        ));
        m.apply(at(292, end(1, 500, 88)));
        view(&mut m, 4);
        m.on_key(code(KeyCode::Up));
        m.on_key(code(KeyCode::Enter));
        m
    }

    fn span(
        kind: SpanKind,
        depth: u32,
        label: &str,
        start_ms: f64,
        dur_ms: f64,
        error: bool,
    ) -> SpanView {
        SpanView {
            kind,
            depth,
            label: label.into(),
            start_ms,
            dur_ms,
            error,
            attrs: Vec::new(),
            orphan: false,
            service: String::new(),
            span_kind: String::new(),
            resource: Vec::new(),
            scope: String::new(),
            span_id: String::new(),
            events: Vec::new(),
            links: Vec::new(),
        }
    }

    #[test]
    fn until_the_trace_arrives_it_shows_what_the_feed_knows() {
        let mut m = inspecting();
        assert_eq!(
            view(&mut m, 5),
            [
                "POST /orders  ✗ 500  88ms  orders  12:04:31.204  trace 00000000000000000000000000000001",
                "",
                "  loading trace…",
                "",
                "  12:04:31.206   INFO  orders  creating order user=55",
            ]
        );
    }

    #[test]
    fn a_trace_is_a_waterfall_with_the_selected_span_explained() {
        let mut m = inspecting();
        let mut query = span(SpanKind::Db, 1, "SELECT * FROM carts", 1.0, 3.1, false);
        query.attrs = vec![
            ("query".into(), "SELECT *\nFROM carts".into()),
            ("source".into(), "orders/create.go:41".into()),
        ];
        query.service = "orders".into();
        query.span_kind = "client".into();
        query.resource = vec![
            ("service.name".into(), "orders".into()),
            ("telemetry.sdk.name".into(), "encore".into()),
        ];
        query.scope = "encore 0.1.0".into();
        query.span_id = "0202020202020202".into();
        query.events = vec![SpanEvent {
            offset_ms: 1.2,
            name: "retry".into(),
            attrs: vec![("attempt".into(), "2".into())],
        }];
        query.links = vec![SpanLink {
            trace_id: "ab".repeat(16),
            span_id: "cd".repeat(8),
            attrs: vec![("reason".into(), "batch".into())],
        }];
        let mut request = span(SpanKind::Request, 0, "orders.Create", 0.0, 88.0, true);
        request.service = "orders".into();
        request.span_kind = "server".into();
        let mut charge = span(SpanKind::Rpc, 1, "billing.Charge", 4.0, 71.0, true);
        charge.service = "orders".into();
        charge.span_kind = "client".into();
        m.apply(at(
            300,
            RunEvent::Trace(TraceView {
                trace_id: format!("{:032x}", 1),
                spans: vec![request, query, charge],
                error: None,
                complete: true,
            }),
        ));
        m.on_key(code(KeyCode::Down));
        let rows = view(&mut m, 31);
        assert_eq!(
            rows[2..],
            [
                " SPAN                                          0ms          22ms         44ms         66ms       88ms",
                " ✗ orders orders.Create                        ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━     88ms",
                "▌├ orders SELECT * FROM carts                   ██                                                       3.1ms",
                " └ ✗ orders billing.Charge                       ████████████████████████████████████████████             71ms",
                "──────────────────────────────────────────────────────────────────────────────────────────────────────────────",
                " orders SELECT * FROM carts",
                "   service   orders",
                "   kind      client",
                "   duration  3.1ms",
                "   start     +1.0ms",
                "   span id   0202020202020202",
                " attributes",
                "   query   SELECT *",
                "           FROM carts",
                "   source  orders/create.go:41",
                " resource",
                "   service.name        orders",
                "   telemetry.sdk.name  encore",
                " scope  encore 0.1.0",
                " events",
                "   +1.2ms retry",
                "     attempt  2",
                " links",
                "   trace abababababababababababababababab span cdcdcdcdcdcdcdcd",
                "     reason  batch",
                "",
                "",
                "",
                "",
            ]
        );

        // `o` opens where the span came from.
        assert_eq!(
            m.on_key(key('o')),
            Some(crate::app::Action::OpenEditor {
                file: "orders/create.go".into(),
                line: 41
            })
        );
    }

    #[test]
    fn a_span_whose_parent_has_not_arrived_stands_apart() {
        let mut m = inspecting();
        let mut orphan = span(SpanKind::Request, 0, "GET /", 3.0, 5.0, false);
        orphan.orphan = true;
        m.apply(at(
            300,
            RunEvent::Trace(TraceView {
                trace_id: format!("{:032x}", 1),
                spans: vec![
                    span(SpanKind::Request, 0, "GET /greetings", 0.0, 10.0, false),
                    span(SpanKind::Request, 1, "GET /greetings", 1.0, 8.0, false),
                    span(SpanKind::Http, 2, "GET", 2.0, 6.0, false),
                    orphan,
                    span(SpanKind::Request, 1, "GET /", 4.0, 3.0, false),
                    span(SpanKind::Db, 2, "SELECT greetings", 5.0, 1.0, false),
                ],
                error: None,
                complete: false,
            }),
        ));
        let names: Vec<String> = view(&mut m, 9)[3..9]
            .iter()
            .map(|row| {
                row.chars()
                    .take(30)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        assert_eq!(
            names,
            [
                "▌GET /greetings",
                " └ GET /greetings",
                "   └ GET",
                " ⋯ GET /",
                " └ GET /",
                "   └ SELECT greetings",
            ]
        );
    }

    #[test]
    fn every_row_names_its_service() {
        let mut m = inspecting();
        let by = |service: &str, mut span: SpanView| {
            span.service = service.into();
            span.span_kind = match span.kind {
                SpanKind::Request => "server",
                _ => "client",
            }
            .into();
            span
        };
        m.apply(at(
            300,
            RunEvent::Trace(TraceView {
                trace_id: format!("{:032x}", 1),
                spans: vec![
                    by(
                        "api",
                        span(SpanKind::Request, 0, "GET /greetings", 0.0, 10.0, false),
                    ),
                    by(
                        "typescript",
                        span(SpanKind::Request, 1, "GET /greetings", 1.0, 8.0, false),
                    ),
                    by(
                        "typescript",
                        span(SpanKind::Http, 2, "GET", 2.0, 6.0, false),
                    ),
                    by("api", span(SpanKind::Request, 3, "GET /", 3.0, 5.0, false)),
                    by(
                        "python",
                        span(SpanKind::Request, 4, "GET /", 4.0, 3.0, false),
                    ),
                    by(
                        "python",
                        span(SpanKind::Db, 5, "SELECT greetings", 5.0, 1.0, true),
                    ),
                ],
                error: None,
                complete: true,
            }),
        ));
        let names: Vec<String> = view(&mut m, 9)[3..9]
            .iter()
            .map(|row| {
                row.chars()
                    .take(46)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        assert_eq!(
            names,
            [
                "▌api GET /greetings",
                " └ typescript GET /greetings",
                "   └ typescript GET",
                "     └ api GET /",
                "       └ python GET /",
                "         └ ✗ python SELECT greetings",
            ]
        );
        // A bar takes its service's color, by order of appearance.
        let View::Inspector(Inspector {
            trace: TraceState::Loaded(trace),
            ..
        }) = &m.view
        else {
            panic!("no trace");
        };
        let s = theme::SERVICES;
        assert_eq!(bar_colors(trace), [s[0], s[1], s[1], s[0], s[2], s[2]]);
    }

    #[test]
    fn a_request_without_a_trace_says_why() {
        let mut m = inspecting();
        m.apply(at(
            300,
            RunEvent::Trace(TraceView {
                trace_id: format!("{:032x}", 1),
                spans: vec![],
                error: Some("no trace was recorded for this request".into()),
                complete: true,
            }),
        ));
        assert_eq!(
            view(&mut m, 3)[2],
            "  no trace was recorded for this request — press ⏎ to retry."
        );
    }

    #[test]
    fn service_colors_wrap_around_the_palette() {
        let spans = (0..=theme::SERVICES.len())
            .map(|i| {
                let mut s = span(SpanKind::Other, 0, "s", 0.0, 1.0, false);
                s.service = format!("svc{i}");
                s
            })
            .chain([span(SpanKind::Log, 0, "point", 0.0, 0.0, false)])
            .collect();
        let colors = bar_colors(&TraceView {
            trace_id: String::new(),
            spans,
            error: None,
            complete: true,
        });
        assert_eq!(colors[theme::SERVICES.len()], theme::SERVICES[0]);
        assert_eq!(colors.last(), Some(&theme::DIM));
    }

    #[test]
    fn spans_land_on_the_timeline_where_they_ran() {
        let request = span(SpanKind::Request, 0, "r", 0.0, 100.0, false);
        assert_eq!(lane(&request, 100.0, 10), "━━━━━━━━━━");
        let query = span(SpanKind::Db, 1, "q", 50.0, 20.0, false);
        assert_eq!(lane(&query, 100.0, 10), "     ██   ");
        // Too short to be a cell is still a cell: it happened.
        let blip = span(SpanKind::Db, 1, "q", 99.9, 0.01, false);
        assert_eq!(lane(&blip, 100.0, 10), "         █");
        let log = span(SpanKind::Log, 1, "l", 30.0, 0.0, false);
        assert_eq!(lane(&log, 100.0, 10), "   ◆      ");
    }
}
