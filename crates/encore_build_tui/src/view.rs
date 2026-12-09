//! Rendering for the Build TUI. Pure presentation over [`Model`] state.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::app::{
    EXPANDED_TAIL, LOG_INDENT, Model, SvcRow, TS_COL, View, log_text_width, wrap_chunks,
};
use crate::event::{BuildState, Severity};
use crate::theme;

/// Draws a full frame. Takes `&mut Model` so the List body's measured geometry
/// can be recorded for the next frame's scroll math (the only mutation here).
pub fn render(frame: &mut Frame, model: &mut Model) {
    match model.view {
        View::Problems => render_problems(frame, model),
        View::List => render_list(frame, model),
    }
}

/// The at-rest view: header, the collapsible service list, a build-level status
/// strip, and the footer.
fn render_list(frame: &mut Frame, model: &mut Model) {
    let strip_h = model.build_log.len().min(2) as u16;
    let banner_h = if model.problems.is_empty() { 0 } else { 1 };
    let [header, banner, body, strip, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(banner_h),
        Constraint::Min(0),
        Constraint::Length(strip_h),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    // Record the body's screen origin and size so the next key/wheel/click event
    // can map to rows and wrap/window against exactly what was drawn.
    model.body_top = body.y;
    model.body_width = body.width;
    model.body_height = body.height;
    let model = &*model;

    render_header(frame, model, header);
    if banner_h == 1 {
        render_problems_banner(frame, model, banner);
    }
    render_services(frame, model, body);
    if strip_h > 0 {
        render_build_strip(frame, model, strip);
    }
    render_footer(frame, model, footer);
}

/// The top line: `encore build · app · target    X/N done  <spinner|status>`.
fn render_header(frame: &mut Frame, model: &Model, area: Rect) {
    let (app, target) = match &model.info {
        Some(i) => (i.app.clone(), i.target.label()),
        None => ("encore build".to_string(), ""),
    };
    let mut spans = vec![
        Span::styled(" encore build", theme::accent()),
        Span::styled(" · ", theme::faint()),
        Span::styled(app, theme::bold(theme::INK)),
    ];
    if !target.is_empty() {
        spans.push(Span::styled(" · ", theme::faint()));
        spans.push(Span::styled(target, theme::dim()));
    }

    let (done, total) = model.progress();
    spans.push(Span::styled(
        format!("    {done}/{total} done"),
        theme::dim(),
    ));

    // Right of the counts: a spinner while building, or the final verdict.
    if model.finished {
        let (glyph, label, color) = if model.any_failed() {
            ("✗", "build failed", theme::CRIT)
        } else {
            ("✓", "build complete", theme::GOOD)
        };
        spans.push(Span::styled(
            format!("  {glyph} {label}"),
            theme::bold(color),
        ));
    } else {
        spans.push(Span::styled(
            format!("  {} building", model.spinner_frame()),
            theme::accent(),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The scrollable list of services. Each row is a header; expanded rows show
/// their log ring indented beneath, with long lines wrapped. Every line is
/// pre-wrapped into visual rows so the viewport windows over `model.scroll`
/// exactly — the same row counts the model uses for its scroll math.
fn render_services(frame: &mut Frame, model: &Model, area: Rect) {
    if model.services.is_empty() {
        let msg = if model.problems.is_empty() {
            "  resolving services…"
        } else {
            "  nothing to build — see problems ([P])"
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(msg, theme::dim()))),
            area,
        );
        return;
    }

    let text_w = log_text_width(area.width as usize);
    let mut rows: Vec<Line> = Vec::new();
    for (i, row) in model.services.iter().enumerate() {
        rows.push(service_header(row, i == model.selected));
        if row.expanded {
            if row.log.is_empty() {
                rows.push(body_line("", "(no output yet)", theme::faint()));
                continue;
            }
            let skip = row.log.len().saturating_sub(EXPANDED_TAIL);
            for entry in row.log.iter().skip(skip) {
                let style = if entry.is_stderr {
                    theme::dim().fg(theme::WARN)
                } else {
                    theme::dim()
                };
                // With wrap off, the line is a single row (clipped by the widget);
                // with it on, the timestamp labels the first visual row and wrapped
                // continuations leave that column blank so the text stays aligned.
                let chunks = if model.wrap {
                    wrap_chunks(&entry.line, text_w)
                } else {
                    vec![entry.line.clone()]
                };
                for (ci, chunk) in chunks.iter().enumerate() {
                    let ts = if ci == 0 { entry.ts.as_str() } else { "" };
                    rows.push(body_line(ts, chunk, style));
                }
            }
        }
    }

    let height = area.height as usize;
    let start = model.scroll.min(rows.len().saturating_sub(height));
    let visible: Vec<Line> = rows.into_iter().skip(start).take(height).collect();
    frame.render_widget(Paragraph::new(visible), area);
}

/// A log line (or wrapped continuation) under an expanded row: the base indent,
/// then a fixed-width timestamp column (dimmed; blank on continuations), then the
/// text. The column widths mirror [`log_text_width`]'s reservation so the wrapped
/// text never overflows the row.
fn body_line(ts: &str, text: &str, style: Style) -> Line<'static> {
    Line::from(vec![
        Span::raw(format!("{:indent$}", "", indent = LOG_INDENT)),
        Span::styled(format!("{ts:<TS_COL$}"), theme::faint()),
        Span::styled(text.to_string(), style),
    ])
}

/// One service's header line: selection bar, expand caret, status glyph, name,
/// state label, and a failure reason or the latest-output hint.
fn service_header(row: &SvcRow, selected: bool) -> Line<'static> {
    let color = theme::state_color(row.state);
    let caret = if row.expanded { "▾" } else { "▸" };
    let bar = if selected { "▌" } else { " " };

    let mut spans = vec![
        Span::styled(bar.to_string(), theme::accent()),
        Span::styled(format!(" {caret} "), theme::dim()),
        Span::styled(
            format!("{} ", theme::state_glyph(row.state)),
            theme::dim().fg(color),
        ),
        Span::styled(
            format!("{:<14}", row.name),
            if selected {
                theme::bold(theme::INK)
            } else {
                theme::dim().fg(theme::INK)
            },
        ),
        Span::styled(format!("{:<10}", row.state.label()), theme::dim().fg(color)),
    ];

    // A failure reason takes priority; otherwise a collapsed row hints its
    // latest output line.
    let trailing = if row.state == BuildState::Failed {
        row.detail.clone()
    } else if !row.expanded {
        row.hint().map(|h| h.to_string())
    } else {
        None
    };
    if let Some(text) = trailing {
        let style = if row.state == BuildState::Failed {
            theme::dim().fg(theme::CRIT)
        } else {
            theme::faint()
        };
        spans.push(Span::styled(truncate(&text, 60), style));
    }
    Line::from(spans)
}

/// The build-level status strip: the most recent `==> …` lines, dimmed.
fn render_build_strip(frame: &mut Frame, model: &Model, area: Rect) {
    let take = area.height as usize;
    let skip = model.build_log.len().saturating_sub(take);
    let lines: Vec<Line> = model
        .build_log
        .iter()
        .skip(skip)
        .map(|e| {
            let style = if e.is_stderr {
                theme::dim().fg(theme::WARN)
            } else {
                theme::dim()
            };
            let mut spans = vec![Span::raw(" ".to_string())];
            if !e.ts.is_empty() {
                spans.push(Span::styled(format!("{} ", e.ts), theme::faint()));
            }
            spans.push(Span::styled(e.line.clone(), style));
            Line::from(spans)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

/// A one-line banner noting non-fatal problems while the list is shown.
fn render_problems_banner(frame: &mut Frame, model: &Model, area: Rect) {
    let n = model.problems.len();
    let word = if n == 1 { "problem" } else { "problems" };
    let text = format!(" {n} {word} — press [P] to view");
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(text, theme::bold(theme::WARN)))),
        area,
    );
}

/// The Problems view: the full rendered diagnostics, scrollable.
fn render_problems(frame: &mut Frame, model: &Model) {
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(" problems", theme::bold(theme::CRIT)),
            Span::styled(format!("  ({})", model.problems.len()), theme::dim()),
        ])),
        header,
    );

    let mut lines: Vec<Line> = Vec::new();
    for d in &model.problems {
        let tag = match d.severity {
            Severity::Error => Span::styled("error", theme::bold(theme::CRIT)),
            Severity::Warning => Span::styled("warning", theme::bold(theme::WARN)),
        };
        lines.push(Line::from(vec![
            tag,
            Span::styled(format!("  {}", d.summary), theme::bold(theme::INK)),
        ]));
        for line in d.rendered.lines() {
            lines.push(Line::from(Span::styled(line.to_string(), theme::dim())));
        }
        lines.push(Line::default());
    }
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((model.problems_scroll as u16, 0)),
        body,
    );

    render_footer(frame, model, footer);
}

fn render_footer(frame: &mut Frame, model: &Model, area: Rect) {
    if let Some(msg) = &model.status_msg {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(format!(" {msg}"), theme::accent()))),
            area,
        );
        return;
    }
    let list_keys = [
        ("↑↓", "select"),
        ("↵", "expand"),
        ("a", "all"),
        ("S", if model.wrap { "wrap ✓" } else { "wrap ✗" }),
        ("q", "quit"),
    ];
    let keys: &[(&str, &str)] = match model.view {
        View::List => &list_keys,
        View::Problems => &[("↑↓", "scroll"), ("esc", "back"), ("q", "quit")],
    };
    let mut spans = Vec::new();
    for (k, label) in keys {
        spans.push(Span::styled(format!(" [{k}]"), theme::accent()));
        spans.push(Span::styled(label.to_string(), theme::dim()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

// ---- helpers --------------------------------------------------------------

/// Truncates `s` to `max` display chars, adding an ellipsis when cut.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let kept: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{kept}…")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Model;
    use crate::event::{BuildEvent, BuildState, OutputChunk, ServiceUpdate};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn service_state(service: &str, state: BuildState) -> BuildEvent {
        BuildEvent::ServiceState(ServiceUpdate {
            service: service.into(),
            state,
            detail: None,
        })
    }

    fn output(service: &str, line: &str, ts: &str) -> BuildEvent {
        BuildEvent::Output(OutputChunk {
            service: service.into(),
            line: line.into(),
            is_stderr: false,
            ts: ts.into(),
        })
    }

    /// Renders `model` at `w`×`h` and returns the frame as one string per row.
    fn rows(model: &mut Model, w: u16, h: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| render(f, model)).unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect()
    }

    #[test]
    fn timestamp_precedes_log_text_in_its_own_column() {
        let mut m = Model::default();
        m.apply(service_state("users", BuildState::Building));
        m.services[0].expanded = true;
        m.apply(output("users", "compiling", "12:34:56.789"));

        let rows = rows(&mut m, 60, 8);
        let log = rows
            .iter()
            .find(|r| r.contains("compiling"))
            .expect("the expanded log line should render");
        // LOG_INDENT (6) spaces, then the stamp, then a one-space gap (TS_COL is
        // 12+1), then the text — so the text sits at column LOG_INDENT + TS_COL.
        assert_eq!(log.trim_end(), "      12:34:56.789 compiling");
        assert_eq!(&log[..LOG_INDENT], "      ");
        assert_eq!(&log[LOG_INDENT..LOG_INDENT + TS_COL], "12:34:56.789 ");
    }

    #[test]
    fn wrapped_continuation_leaves_the_timestamp_column_blank() {
        let mut m = Model::default();
        m.apply(service_state("users", BuildState::Building));
        m.services[0].expanded = true;
        // Wider than the text column at width 60 (60-6-13 = 41), so it wraps.
        m.apply(output("users", &"x".repeat(50), "12:34:56.789"));

        let rows = rows(&mut m, 60, 10);
        let stamped = rows
            .iter()
            .position(|r| r.contains("12:34:56.789"))
            .unwrap();
        // The continuation row holds the overflow with a blank timestamp column.
        let cont = &rows[stamped + 1];
        assert_eq!(&cont[LOG_INDENT..LOG_INDENT + TS_COL], " ".repeat(TS_COL));
        assert!(cont.trim_end().ends_with('x'));
    }
}
