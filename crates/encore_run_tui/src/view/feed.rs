//! The feed: what the run is doing, one entry per thing that happened.
//!
//! A request is a row from the moment it arrives, updated in place as it goes:
//! the status and latency fill in when it ends, and what it caused — log lines,
//! calls to other services, a cold start or a database it had to wait for —
//! hangs under it as a tree. A service's startup is one line with its output
//! folded away, a database starting and a reload are one line each, and
//! anything nothing in particular caused is a line of its own.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use encore_run_model::{
    Entry, Ev, Level, LogRec, ReqEnd, ReqStart, Row, StartRec, StartupEnd, display_app_name,
    human_ms,
};

use super::{fit, tree, wrap};
use crate::app::{Link, Model, row_visible};
use crate::event::{ProblemKind, ReqSource, UnitKind};
use crate::theme;

/// A gap between entries longer than this is pointed out.
const QUIET_MS: u64 = 30_000;
/// The width of the path column.
const PATH: usize = 26;
/// The narrowest and widest the service column gets.
const SVC_MIN: usize = 9;
const SVC_MAX: usize = 24;
/// The width of the latency bar, in cells.
const BAR: usize = 10;
/// The latency that fills the bar. Most requests in development take well
/// under this, so the bar tells them apart; anything slower is simply full.
const BAR_FULL_MS: f64 = 200.0;
/// A request slower than this is worth a second look.
const SLOW_MS: u64 = 500;
/// The indent of an entry's children: a little, not the width of a timestamp.
const INDENT: &str = "    ";

pub(super) fn render(frame: &mut Frame, model: &mut Model, area: Rect) {
    let width = area.width as usize;
    let mut lines: Vec<Line> = Vec::new();
    // The URLs on each of `lines`.
    let mut row_links = Vec::new();
    // How many columns each of `lines` leads with that aren't content: the
    // margin, the tree, the hang of a wrapped row. Left out of a copy.
    let mut gutters = Vec::new();
    let mut spans = Vec::new();
    let mut heads = Vec::new();
    // When the entry before last had anything to say, for the quiet divider.
    let mut last_ts: Option<u64> = None;
    for i in 0..model.feed.len() {
        let entry = model.feed.get(i).expect("in range");
        let serial = model.feed.serial(i);
        let mut entry_lines = entry_lines(model, entry, serial);
        if entry_lines.is_empty() {
            continue;
        }
        // Its header: the first of its lines, after any divider.
        let mut head = 0;
        if let Some(last) = last_ts
            && entry.ts > last.saturating_add(QUIET_MS)
        {
            entry_lines.insert(0, quiet_divider(entry.ts - last, width));
            head = 1;
        }
        last_ts = Some(last_ts.unwrap_or(0).max(entry.last_ts));
        let first = lines.len();
        for (i, FeedLine { line, hang, gutter }) in entry_lines.into_iter().enumerate() {
            let from = lines.len();
            for (j, row) in wrap(line, width, &hang).into_iter().enumerate() {
                lines.push(row.line);
                row_links.push(row.links);
                gutters.push(if j == 0 { gutter } else { row.lead });
            }
            if i == head {
                heads.push((serial, from..lines.len()));
            }
        }
        spans.push((serial, first, lines.len() - first));
    }

    let height = area.height as usize;
    let start = model.set_layout(usize::from(area.y), height, lines.len(), spans);
    model.layout.heads = heads;
    model.layout.left = usize::from(area.x);
    model.layout.gutters = gutters;
    model.layout.text = lines
        .iter()
        .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect())
        .collect();
    let end = (start + height).min(lines.len());
    let mut visible: Vec<Line> = lines.drain(start..end).collect();
    model.layout.links = (start..end)
        .zip(area.y..)
        .flat_map(|(i, row)| {
            std::mem::take(&mut row_links[i])
                .into_iter()
                .map(move |(cols, url)| Link {
                    row,
                    cols: area.x + cols.start as u16..area.x + cols.end as u16,
                    url,
                })
        })
        .collect();
    if let Some(drag) = model.drag {
        for (i, line) in visible.iter_mut().enumerate() {
            if let Some(cols) = drag.cols(start + i) {
                *line = super::highlight(std::mem::take(line), cols);
            }
        }
    }
    if visible.is_empty() {
        visible.push(Line::from(Span::styled("  starting…", theme::faint())));
    }
    frame.render_widget(Paragraph::new(visible), area);
}

/// A line of the feed, and what leads each row it wraps onto when it is too
/// long for the screen.
struct FeedLine {
    line: Line<'static>,
    hang: Vec<Span<'static>>,
    /// How many columns it leads with that aren't content, like its fold
    /// marker or its place in a tree.
    gutter: usize,
}

impl FeedLine {
    /// A line whose wrapped rows line up under what follows its first `lead`
    /// spans: under the text after a timestamp, say.
    fn under(line: Line<'static>, lead: usize) -> Self {
        let hang = blank(&line.spans[..lead.min(line.spans.len())]);
        FeedLine {
            gutter: margin(&line),
            line,
            hang: vec![hang],
        }
    }
}

/// The columns of the margin `line` starts with: the blank or the fold marker
/// in front of a timestamp.
fn margin(line: &Line) -> usize {
    line.spans
        .iter()
        .flat_map(|s| s.content.chars())
        .take(2)
        .take_while(|c| matches!(c, ' ' | '▸' | '▾' | '▌'))
        .count()
}

/// As much space as `spans` take up.
fn blank(spans: &[Span]) -> Span<'static> {
    Span::raw(" ".repeat(spans.iter().map(|s| s.content.chars().count()).sum()))
}

/// `──── 3m 30s quiet ────────`, across the feed.
fn quiet_divider(gap_ms: u64, width: usize) -> FeedLine {
    let label = format!(" {} quiet ", human_ms(gap_ms));
    let lead = 13;
    let tail = width.saturating_sub(lead + label.chars().count());
    let line = Line::from(vec![
        Span::styled("─".repeat(lead), theme::line()),
        Span::styled(label, theme::dim()),
        Span::styled("─".repeat(tail), theme::line()),
    ]);
    FeedLine::under(line, 0)
}

/// The lines an entry takes up: none if the filter hides it.
fn entry_lines(model: &Model, entry: &Entry, serial: u64) -> Vec<FeedLine> {
    if !model.entry_visible(entry) {
        return Vec::new();
    }
    match entry.head.as_ref().map(|h| &h.ev) {
        Some(Ev::RequestStart(req)) => request_lines(model, entry, req, serial),
        Some(Ev::StartupStart(_)) => startup_lines(model, entry, serial),
        Some(Ev::ReloadStart { paths }) => reload_lines(model, entry, paths),
        Some(Ev::Start(start)) => infra_start_lines(model, entry, start),
        _ => loose_lines(model, entry),
    }
}

// ---- requests -------------------------------------------------------------

fn request_lines(model: &Model, entry: &Entry, req: &ReqStart, serial: u64) -> Vec<FeedLine> {
    let selected = model.selected == Some(serial);
    let end = entry.request_end();
    let elapsed = model.now_ms.saturating_sub(entry.ts);
    let ink = if selected { theme::WHITE } else { theme::INK };

    let tag_style = match req.source {
        ReqSource::Http => theme::bold(ink),
        _ => theme::bold(theme::INFO),
    };
    let children = child_lines(model, entry, &req.svc, false);
    let expanded = model.expanded(serial, entry);
    let mut spans = vec![
        marker(children.is_empty(), expanded, selected),
        Span::styled(
            format!("{} ", model.time.hms_millis(entry.ts)),
            if selected {
                theme::dim()
            } else {
                theme::faint()
            },
        ),
        Span::styled(fit(req.tag(), 7), tag_style),
        Span::styled(fit(&req.path, PATH), theme::fg(ink)),
    ];
    spans.extend(status_spans(req, end));
    let latency = end.map_or(elapsed, |e| e.dur_ms);
    let slow = latency >= SLOW_MS;
    let latency_color = match (end, slow) {
        (None, _) | (_, true) => theme::WARN,
        _ => ink,
    };
    spans.push(Span::styled(
        format!("{:>7}  ", human_ms(latency)),
        theme::fg(latency_color),
    ));
    spans.extend(bar(latency, end));
    spans.push(Span::styled(
        format!("  {}", fit(&req.svc, svc_width(model))),
        if selected {
            theme::fg(theme::INK)
        } else {
            theme::dim()
        },
    ));
    match end {
        None => spans.push(Span::styled(" in flight", theme::faint())),
        Some(end) if end.held_ms > 0 => spans.push(Span::styled(
            format!(" cold start {}", human_ms(end.held_ms)),
            theme::fg(theme::WARN),
        )),
        Some(_) => {}
    }
    let mut head = Line::from(spans);
    if selected {
        head = head.style(Style::default().bg(theme::SELECTED_BG));
    }

    let mut lines = vec![FeedLine::under(head, 2)];
    if expanded {
        lines.extend(children);
    }
    lines
}

/// What leads an entry's line: whether what hangs under it is shown, when
/// anything does.
fn marker(childless: bool, expanded: bool, selected: bool) -> Span<'static> {
    let marker = match (childless, expanded, selected) {
        (false, false, _) => "▸ ",
        (false, true, _) => "▾ ",
        (true, _, true) => "▌ ",
        (true, _, false) => "  ",
    };
    Span::styled(
        marker,
        if selected {
            theme::accent()
        } else {
            theme::faint()
        },
    )
}

/// The status column: `  200 `, `✗ 500 `, `  ack ` for a delivery that
/// succeeded, a spinner's stand-in while the request is in flight.
fn status_spans(req: &ReqStart, end: Option<&ReqEnd>) -> Vec<Span<'static>> {
    let Some(end) = end else {
        return vec![Span::styled("  ◍   ", theme::fg(theme::WARN))];
    };
    let failed = end.level() == Level::Error;
    let text = match (req.source, end.status) {
        (_, 0) => "---".to_string(),
        (ReqSource::PubSub, 200..=299) => "ack".to_string(),
        (_, status) => status.to_string(),
    };
    let style = if failed {
        theme::bold(theme::CRIT)
    } else {
        theme::fg(theme::status_color(end.status))
    };
    vec![Span::styled(
        format!("{} {text:>3} ", if failed { "✗" } else { " " }),
        style,
    )]
}

/// The latency bar: how long the request took, with the part spent held for a
/// cold start drawn apart from the part the handler took.
fn bar(latency_ms: u64, end: Option<&ReqEnd>) -> Vec<Span<'static>> {
    const EIGHTHS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let fraction = (latency_ms as f64 / BAR_FULL_MS).clamp(0.0, 1.0);
    // In eighths of a cell, and never nothing: a request took *some* time.
    let total = ((fraction * (BAR * 8) as f64).round() as usize).max(1);
    let held = end.map_or(0, |e| e.held_ms.min(e.dur_ms));
    let cold_cells = if latency_ms == 0 {
        0
    } else {
        // Whole cells, so the two parts meet on a cell boundary.
        (total as f64 * held as f64 / latency_ms as f64 / 8.0).round() as usize
    };
    let rest = total.saturating_sub(cold_cells * 8);
    let color = match end {
        None => theme::WARN,
        Some(e) if e.level() == Level::Error => theme::CRIT,
        Some(e) if e.dur_ms >= SLOW_MS => theme::WARN,
        Some(_) => theme::BAR,
    };
    let hot = format!("{}{}", "█".repeat(rest / 8), EIGHTHS[rest % 8]);
    let used = cold_cells + hot.chars().count();
    vec![
        Span::styled("▒".repeat(cold_cells), theme::fg(theme::COLD)),
        Span::styled(hot, theme::fg(color)),
        Span::raw(" ".repeat(BAR.saturating_sub(used))),
    ]
}

// ---- what hangs under an entry --------------------------------------------

/// The entry's visible rows as a tree, indented a little under its head line.
/// `unfold` shows the rows that are folded away, too.
fn child_lines(model: &Model, entry: &Entry, entry_svc: &str, unfold: bool) -> Vec<FeedLine> {
    let rows: Vec<&Row> = entry
        .rows
        .iter()
        .filter(|row| row_visible(model, row, unfold))
        // What a reload turns up is told in the Errors view, and what the
        // app's policies make of it in the Policies view; the feed says only
        // that it happened.
        .filter(|row| {
            !matches!(
                row.rec.ev,
                Ev::Diagnostic { .. } | Ev::Problem { .. } | Ev::Policy { .. }
            )
        })
        .collect();
    let base = rows.iter().map(|r| r.depth()).min().unwrap_or(1);
    let depths: Vec<usize> = rows.iter().map(|r| (r.depth() - base) as usize).collect();
    rows.iter()
        .zip(tree(&depths))
        .map(|(row, branch)| {
            let mut spans = vec![Span::styled(format!("{INDENT}{branch}"), theme::line())];
            spans.extend(row_spans(model, row, entry_svc));
            // The tree carries on beside the rows a long one wraps onto, which
            // line up under what follows its label.
            let label = match row.rec.ev {
                Ev::Log(_) | Ev::CallStart(_) | Ev::StartupStart(_) | Ev::Wait(_) => 6,
                _ => 0,
            };
            let gutter = INDENT.len() + branch.chars().count();
            let branch = branch.replace('├', "│").replace('└', " ");
            FeedLine {
                gutter,
                line: Line::from(spans),
                hang: vec![Span::styled(
                    format!("{INDENT}{branch}{}", " ".repeat(label)),
                    theme::line(),
                )],
            }
        })
        .collect()
}

/// One row's content, after its place in the tree.
fn row_spans(model: &Model, row: &Row, entry_svc: &str) -> Vec<Span<'static>> {
    let elapsed = human_ms(model.now_ms.saturating_sub(row.rec.ts));
    match &row.rec.ev {
        Ev::Log(log) => log_spans(log, log.svc != entry_svc),
        Ev::Output(out) => {
            let mut spans = Vec::new();
            // Like a log line: named when it is some other service's.
            if out.svc != entry_svc {
                spans.push(Span::styled(format!("{}  ", out.svc), theme::dim()));
            }
            spans.push(Span::styled(
                out.line.clone(),
                if out.stderr {
                    theme::fg(theme::WARN)
                } else {
                    theme::dim()
                },
            ));
            spans
        }
        Ev::CallStart(call) => {
            let mut spans = vec![
                Span::styled("CALL  ", theme::accent()),
                Span::styled(format!("{}  ", call.svc), theme::ink()),
                Span::styled(
                    format!("{} {}  ", call.tag(), call.path)
                        .trim_start()
                        .to_string(),
                    theme::dim(),
                ),
            ];
            match row.end.as_ref().map(|e| &e.ev) {
                Some(Ev::CallEnd { end, .. }) => {
                    let ok = end.level() != Level::Error && end.status < 400;
                    spans.push(Span::styled(
                        format!("{} {} ", if ok { "✓" } else { "✗" }, end.status),
                        theme::fg(theme::status_color(end.status)),
                    ));
                    spans.push(Span::styled(human_ms(end.dur_ms), theme::faint()));
                }
                _ => spans.push(Span::styled(format!("◍ {elapsed}"), theme::fg(theme::WARN))),
            }
            spans
        }
        Ev::StartupStart(start) => {
            let end = row.end.as_ref().map(|e| &e.ev);
            let outcome = match end {
                Some(Ev::StartupEnd { end, .. }) => Some(end),
                _ => None,
            };
            let mut spans = vec![
                startup_label(outcome),
                Span::styled(unit_noun(start.kind), theme::dim()),
                Span::styled(format!("{}  ", start.svc), theme::bold(theme::INK)),
            ];
            match end {
                Some(Ev::StartupEnd { end, .. }) if end.ok => {
                    let mut facts = Vec::new();
                    if let Some(build) = end.build_ms {
                        facts.push(format!("build {}", human_ms(build)));
                    }
                    if let Some(port) = end.port {
                        facts.push(format!("listening :{port}"));
                    }
                    spans.push(Span::styled(
                        format!("{}  ", facts.join(" · ")),
                        theme::dim(),
                    ));
                    spans.push(Span::styled(human_ms(end.dur_ms), theme::faint()));
                    spans.extend(folded_note(model, end.lines));
                }
                Some(Ev::StartupEnd { end, .. }) if end.stopped => spans.push(Span::styled(
                    format!("stopped after {}", human_ms(end.dur_ms)),
                    theme::dim(),
                )),
                Some(Ev::StartupEnd { end, .. }) => spans.push(Span::styled(
                    format!("failed after {}", human_ms(end.dur_ms)),
                    theme::fg(theme::CRIT),
                )),
                _ => spans.push(Span::styled(format!("◍ {elapsed}"), theme::fg(theme::WARN))),
            }
            spans
        }
        Ev::Wait(wait) => wait_spans(wait, row.end.as_ref().map(|e| &e.ev), &elapsed),
        Ev::Note { level, text } => vec![Span::styled(
            text.clone(),
            theme::fg(theme::level_color(*level)),
        )],
        // Everything else has no row of its own inside an entry.
        _ => Vec::new(),
    }
}

fn log_spans(log: &LogRec, name_service: bool) -> Vec<Span<'static>> {
    let severe = log.level >= Level::Error;
    let level = theme::level_color(log.level);
    let mut spans = vec![Span::styled(
        fit(log.level.label(), 6),
        if severe {
            theme::bold(level)
        } else {
            theme::fg(level)
        },
    )];
    // The service goes without saying, unless the line is some other service's.
    if name_service {
        spans.push(Span::styled(format!("{}  ", log.svc), theme::dim()));
    }
    spans.push(Span::styled(log.msg.clone(), theme::ink()));
    if !log.fields.is_empty() {
        let fields: Vec<String> = log.fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
        spans.push(Span::styled(
            format!(" {}", fields.join(" ")),
            theme::faint(),
        ));
    }
    spans
}

/// A piece of infrastructure starting on first use:
/// `START postgres db orders  migrated  190ms`.
fn start_spans(start: &StartRec, end: Option<&Ev>, elapsed: &str) -> Vec<Span<'static>> {
    // The row is the `starting` record until the outcome completes it; a start
    // first heard of when it was over is its own outcome.
    let outcome = match end {
        Some(Ev::Start(done)) => Some(done),
        _ if start.state != "starting" => Some(start),
        _ => None,
    };
    // One whose resource was taken out of the app as it started neither
    // came up nor failed.
    let label = match outcome {
        Some(done) if done.state == "stopped" => Span::styled("START ", theme::bold(theme::DIM)),
        outcome => start_label(outcome.map(|done| done.state != "failed")),
    };
    let mut spans = vec![
        label,
        Span::styled(format!("{} ", start.label()), theme::dim()),
        Span::styled(format!("{}  ", start.name), theme::bold(theme::INK)),
    ];
    match outcome {
        Some(done) if done.state == "failed" => {
            spans.push(Span::styled("failed  ", theme::fg(theme::CRIT)));
            spans.push(Span::styled(done.detail.clone(), theme::dim()));
        }
        Some(done) if done.state == "stopped" => {
            spans.push(Span::styled(
                format!("stopped after {}", human_ms(done.dur_ms)),
                theme::dim(),
            ));
        }
        Some(done) => {
            spans.push(Span::styled(format!("{}  ", done.detail), theme::dim()));
            spans.push(Span::styled(human_ms(done.dur_ms), theme::faint()));
        }
        None => spans.push(Span::styled(format!("◍ {elapsed}"), theme::fg(theme::WARN))),
    }
    spans
}

/// The width of the service column: the run's longest service name, so none
/// is cut short, within reason.
fn svc_width(model: &Model) -> usize {
    let longest = model.services.iter().map(|s| s.name.chars().count()).max();
    longest.unwrap_or(0).clamp(SVC_MIN, SVC_MAX)
}

/// `START `, in the color of how the start went: still going, done, or
/// failed (`ok` is `None`, true, or false).
fn start_label(ok: Option<bool>) -> Span<'static> {
    let color = match ok {
        None => theme::WARN,
        Some(true) => theme::GOOD,
        Some(false) => theme::CRIT,
    };
    Span::styled("START ", theme::bold(color))
}

/// A startup's `START`, coloured by how it ended: one the daemon stopped on
/// its way neither came up nor failed.
fn startup_label(end: Option<&StartupEnd>) -> Span<'static> {
    match end {
        Some(end) if end.stopped => Span::styled("START ", theme::bold(theme::DIM)),
        end => start_label(end.map(|end| end.ok)),
    }
}

/// What is starting, as a startup row names it: `svc ` or `frontend `.
fn unit_noun(kind: UnitKind) -> &'static str {
    match kind {
        UnitKind::Service => "svc ",
        UnitKind::Frontend => "frontend ",
    }
}

/// A request held up by infrastructure starting:
/// `WAIT  for postgres database orders  190ms`.
fn wait_spans(wait: &StartRec, end: Option<&Ev>, elapsed: &str) -> Vec<Span<'static>> {
    let mut spans = vec![
        Span::styled("WAIT  ", theme::bold(theme::WARN)),
        Span::styled(format!("for {} ", wait.noun()), theme::dim()),
        Span::styled(format!("{}  ", wait.name), theme::ink()),
    ];
    match end {
        Some(Ev::Wait(done)) if done.state == "failed" => {
            spans.push(Span::styled("failed", theme::fg(theme::CRIT)));
        }
        Some(Ev::Wait(done)) if done.state == "stopped" => spans.push(Span::styled(
            format!("stopped after {}", human_ms(done.dur_ms)),
            theme::dim(),
        )),
        Some(Ev::Wait(done)) => spans.push(Span::styled(human_ms(done.dur_ms), theme::faint())),
        _ => spans.push(Span::styled(format!("◍ {elapsed}"), theme::fg(theme::WARN))),
    }
    spans
}

/// `⋯ 4 startup lines`, and how to see them.
fn folded_note(model: &Model, lines: u32) -> Vec<Span<'static>> {
    if lines == 0 || model.expand_startup {
        return Vec::new();
    }
    let noun = if lines == 1 { "line" } else { "lines" };
    vec![
        Span::styled(format!("   ⋯ {lines} startup {noun} "), theme::faint()),
        Span::styled("z", theme::bold(theme::DIM)),
    ]
}

// ---- startups and reloads -------------------------------------------------

/// The run's own voice in the feed: a timestamp and `•`, or `▲` / `✗` when it
/// isn't good news. Not `▸`: that marks an entry with something folded under
/// it, and there is nothing under these to unfold.
fn narration(
    model: &Model,
    ts: u64,
    mark: &str,
    color: ratatui::style::Color,
) -> Vec<Span<'static>> {
    vec![
        Span::styled(format!("  {} ", model.time.hms_millis(ts)), theme::faint()),
        Span::styled(format!("{mark} "), theme::fg(color)),
    ]
}

/// A startup as `START svc users  900ms · build 400ms`, with what the service
/// wrote while coming up under it.
fn startup_lines(model: &Model, entry: &Entry, serial: u64) -> Vec<FeedLine> {
    let Some(start) = entry.startup() else {
        return Vec::new();
    };
    let selected = model.selected == Some(serial);
    let expanded = model.expanded(serial, entry);
    // Everything it wrote, the routine lines included.
    let children = child_lines(model, entry, &start.svc, true);
    let mut spans = vec![
        marker(children.is_empty(), expanded, selected),
        Span::styled(
            format!("{} ", model.time.hms_millis(entry.ts)),
            if selected {
                theme::dim()
            } else {
                theme::faint()
            },
        ),
        startup_label(entry.startup_end()),
        Span::styled(unit_noun(start.kind), theme::dim()),
        Span::styled(format!("{}  ", start.svc), theme::bold(theme::INK)),
    ];
    match entry.startup_end() {
        None => {
            spans.push(Span::styled(
                format!("◍ {}", human_ms(model.now_ms.saturating_sub(entry.ts))),
                theme::fg(theme::WARN),
            ));
        }
        Some(end) if end.ok => {
            let mut facts = vec![human_ms(end.dur_ms)];
            if let Some(build) = end.build_ms {
                facts.push(format!("build {}", human_ms(build)));
            }
            spans.push(Span::styled(facts.join(" · "), theme::dim()));
        }
        Some(end) if end.stopped => {
            spans.push(Span::styled(
                format!("stopped after {}", human_ms(end.dur_ms)),
                theme::dim(),
            ));
        }
        Some(end) => {
            spans.push(Span::styled(
                format!("failed after {}  ", human_ms(end.dur_ms)),
                theme::fg(theme::CRIT),
            ));
            spans.push(Span::styled("e", theme::bold(theme::INK)));
            spans.push(Span::styled(" errors", theme::dim()));
        }
    }
    let mut head = Line::from(spans);
    if selected {
        head = head.style(Style::default().bg(theme::SELECTED_BG));
    }
    let mut lines = vec![FeedLine::under(head, 2)];
    if expanded {
        lines.extend(children);
    }
    lines
}

fn reload_lines(model: &Model, entry: &Entry, paths: &[String]) -> Vec<FeedLine> {
    let changed = match paths {
        [] => "files".to_string(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} +{}", rest.len()),
    };
    let outcome = entry.end.as_ref().map(|e| &e.ev);
    let failed = matches!(outcome, Some(Ev::ReloadEnd { errors, .. }) if *errors > 0);
    // The previous build keeps serving, but the change itself is broken: an
    // error, not a warning.
    let mut spans = if failed {
        narration(model, entry.ts, "✗", theme::CRIT)
    } else {
        narration(model, entry.ts, "•", theme::ACCENT)
    };
    spans.push(Span::styled("changed ", theme::ink()));
    spans.push(Span::styled(changed, theme::accent()));
    match outcome {
        Some(Ev::ReloadEnd {
            affected,
            frontends,
            total,
            errors,
            frontends_changed,
        }) => match (*errors, affected.as_slice()) {
            (0, []) if *frontends_changed => spans.push(Span::styled(
                format!(" · {}", encore_run_model::frontends_added(model.info.watch)),
                theme::dim(),
            )),
            // Shown only for a warning under it: such a reload is otherwise
            // not shown at all (`Entry::reload_without_effect`).
            (0, []) => spans.push(Span::styled(
                " · no running services affected",
                theme::dim(),
            )),
            // A run that follows changes has what a change leaves stale
            // rebuilt at once; one that does not leaves it stale.
            (0, names) => spans.push(Span::styled(
                format!(
                    " · {} {} · {}{}",
                    if model.info.watch {
                        "restarting"
                    } else {
                        "stale:"
                    },
                    names.join(", "),
                    encore_run_model::stale_counts(names.len(), *frontends, *total),
                    if *frontends_changed {
                        " · frontends added or removed"
                    } else {
                        ""
                    }
                ),
                theme::dim(),
            )),
            (n, _) => {
                let noun = if n == 1 { "error" } else { "errors" };
                spans.push(Span::styled(
                    format!(" · {n} {noun} — keeping the previous build running  "),
                    theme::fg(theme::CRIT),
                ));
                spans.push(Span::styled("e", theme::bold(theme::INK)));
                spans.push(Span::styled(" errors", theme::dim()));
            }
        },
        _ => spans.push(Span::styled(" · re-parsing…", theme::dim())),
    }
    let mut lines = vec![FeedLine::under(Line::from(spans), 2)];
    lines.extend(child_lines(model, entry, "", false));
    lines
}

/// A piece of infrastructure starting, as one line that completes in place.
fn infra_start_lines(model: &Model, entry: &Entry, start: &StartRec) -> Vec<FeedLine> {
    let elapsed = human_ms(model.now_ms.saturating_sub(entry.ts));
    let mut spans = vec![Span::styled(
        format!("  {} ", model.time.hms_millis(entry.ts)),
        theme::faint(),
    )];
    spans.extend(start_spans(
        start,
        entry.end.as_ref().map(|e| &e.ev),
        &elapsed,
    ));
    vec![FeedLine::under(Line::from(spans), 1)]
}

// ---- lines nothing in particular caused -----------------------------------

fn loose_lines(model: &Model, entry: &Entry) -> Vec<FeedLine> {
    entry
        .rows
        .iter()
        .filter(|row| row_visible(model, row, false))
        .flat_map(|row| match row.rec.ev {
            Ev::RunStart { .. } => summary_lines(model),
            _ => loose_line(model, row).into_iter().collect(),
        })
        .collect()
}

/// What the run opens with: that it is up, and where to reach it. Redrawn as
/// the gateways and frontends come up.
fn summary_lines(model: &Model) -> Vec<FeedLine> {
    let urls: Vec<(String, &str, &str)> = addresses(model)
        .into_iter()
        .map(|(label, url, suffix)| (format!("{label}:"), url, suffix))
        .collect();
    let label = urls
        .iter()
        .map(|(l, ..)| l.chars().count())
        .max()
        .unwrap_or(0)
        + 2;

    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                format!(
                    "  ● {} is {}running",
                    display_app_name(&model.info.app),
                    if model.opened { "" } else { "already " }
                ),
                theme::bold(theme::GOOD),
            ),
            Span::styled(
                if model.info.watch {
                    "  ·  watching for changes"
                } else {
                    "  ·  watch off"
                },
                theme::dim(),
            ),
        ]),
        Line::default(),
    ];
    for (name, url, suffix) in urls {
        lines.push(Line::from(vec![
            Span::styled(format!("  {}", fit(&name, label)), theme::ink()),
            Span::styled(url.to_string(), theme::accent()),
            Span::styled(suffix, theme::dim()),
        ]));
    }
    if lines.len() > 2 {
        lines.push(Line::default());
    }
    lines
        .into_iter()
        .map(|line| FeedLine::under(line, 1))
        .collect()
}

/// Where the run is reached, as a label, a URL, and what to add to the URL.
fn addresses(model: &Model) -> Vec<(String, &str, &'static str)> {
    let mut urls = Vec::new();
    if !model.info.dashboard_url.is_empty() {
        urls.push((
            "Dev Dashboard".to_string(),
            model.info.dashboard_url.as_str(),
            "",
        ));
    }
    if !model.info.proxy_url.is_empty() {
        // The app port: its index of every part of the app.
        urls.push(("App".to_string(), model.info.proxy_url.as_str(), "/"));
    }
    for (name, url) in &model.gateways.urls {
        let default = model.gateways.urls.len() > 1 && *name == model.gateways.default_gateway;
        let mark = if default { " (default)" } else { "" };
        urls.push((format!("Gateway {name}{mark}"), url.as_str(), ""));
    }
    let mut frontends: Vec<&crate::app::Service> =
        model.services.iter().filter(|s| s.url.is_some()).collect();
    frontends.sort_by(|a, b| a.name.cmp(&b.name));
    for fe in frontends {
        if let Some(url) = fe.url.as_deref() {
            urls.push((format!("Frontend {}", fe.name), url, ""));
        }
    }
    // The databases it reaches elsewhere, as Encore v1 listed them.
    for db in &model.info.external_databases {
        urls.push((format!("Database {}", db.name), db.server.as_str(), ""));
    }
    for topic in &model.info.external_topics {
        urls.push((format!("Topic {}", topic.name), topic.broker.as_str(), ""));
    }
    urls
}

fn loose_line(model: &Model, row: &Row) -> Option<FeedLine> {
    let ts = row.rec.ts;
    let stamp = || Span::styled(format!("  {} ", model.time.hms_millis(ts)), theme::faint());
    let spans = match &row.rec.ev {
        // The startup summary says where to reach the run.
        Ev::RunStart { .. }
        | Ev::Gateway { .. }
        | Ev::Dashboard { .. }
        | Ev::ExternalDatabase { .. }
        | Ev::ExternalTopic { .. } => return None,
        Ev::RunExit { code } => {
            let mut spans = narration(model, ts, "•", theme::ACCENT);
            spans.push(match code {
                0 => Span::styled("stopped", theme::ink()),
                code => Span::styled(
                    format!("stopped with exit code {code}"),
                    theme::fg(theme::CRIT),
                ),
            });
            spans
        }
        Ev::Note { level, text } => {
            if *level < model.min_level {
                return None;
            }
            let (mark, color) = match level {
                Level::Error => ("✗", theme::CRIT),
                Level::Warn => ("▲", theme::WARN),
                Level::Info => ("•", theme::ACCENT),
                _ => ("•", theme::FAINT),
            };
            let mut spans = narration(model, ts, mark, color);
            let text_color = match level {
                Level::Error => theme::CRIT,
                Level::Warn => theme::WARN,
                Level::Info => theme::INK,
                _ => theme::DIM,
            };
            spans.push(Span::styled(text.clone(), theme::fg(text_color)));
            spans
        }
        Ev::Log(log) => {
            let mut spans = vec![stamp()];
            let level = theme::level_color(log.level);
            spans.push(Span::styled(fit(log.level.label(), 6), theme::fg(level)));
            spans.push(Span::styled(
                format!("{} ", fit(&log.svc, svc_width(model))),
                theme::dim(),
            ));
            spans.push(Span::styled(log.msg.clone(), theme::ink()));
            if !log.fields.is_empty() {
                let fields: Vec<String> =
                    log.fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
                spans.push(Span::styled(
                    format!(" {}", fields.join(" ")),
                    theme::faint(),
                ));
            }
            return Some(FeedLine::under(Line::from(spans), 3));
        }
        Ev::Output(out) => {
            let spans = vec![
                stamp(),
                Span::styled(fit(&out.svc, svc_width(model)), theme::dim()),
                Span::styled("│ ", theme::line()),
                Span::styled(
                    out.line.clone(),
                    if out.stderr {
                        theme::fg(theme::WARN)
                    } else {
                        theme::dim()
                    },
                ),
            ];
            // The rows it wraps onto keep to its side of the rule.
            let hang = vec![blank(&spans[..2]), spans[2].clone()];
            let line = Line::from(spans);
            return Some(FeedLine {
                gutter: margin(&line),
                line,
                hang,
            });
        }
        // A unit that failed to build or start already has a line saying so:
        // its startup.
        Ev::Problem {
            kind: ProblemKind::Build | ProblemKind::Startup,
            ..
        } => return None,
        Ev::Problem {
            svc,
            resource,
            summary,
            previous_build,
            ..
        } => {
            let (mark, color) = if *previous_build {
                ("▲", theme::WARN)
            } else {
                ("✗", theme::CRIT)
            };
            let mut spans = narration(model, ts, mark, color);
            let subject = match (svc.as_str(), resource.as_str()) {
                ("", "") => String::new(),
                ("", resource) => format!("{resource}: "),
                (svc, _) => format!("{svc}: "),
            };
            let serving = if *previous_build {
                " — keeping the previous build running"
            } else {
                ""
            };
            spans.push(Span::styled(
                format!("{subject}{summary}{serving}  "),
                theme::fg(color),
            ));
            spans.push(Span::styled("e", theme::bold(theme::INK)));
            spans.push(Span::styled(" errors", theme::dim()));
            spans
        }
        Ev::ProblemResolved { id } => {
            let mut spans = narration(model, ts, "✓", theme::GOOD);
            // `build/billing` → `billing: build`.
            let what = match id.split_once('/') {
                Some((kind, unit)) => format!("{unit}: {kind} problem resolved"),
                None => format!("{id} problem resolved"),
            };
            spans.push(Span::styled(what, theme::fg(theme::GOOD)));
            spans
        }
        Ev::Diagnostic { level, summary, .. } => {
            let (mark, color) = match level {
                Level::Error => ("✗", theme::CRIT),
                _ => ("▲", theme::WARN),
            };
            let mut spans = narration(model, ts, mark, color);
            spans.push(Span::styled(summary.clone(), theme::fg(color)));
            spans
        }
        // A warning, even one that would stop a deploy: the run goes on.
        Ev::Policy {
            policies,
            blocking,
            findings,
        } => {
            if findings.is_empty() {
                let mut spans = narration(model, ts, "✓", theme::GOOD);
                let all = match policies {
                    1 => "policies: 1 policy passed".to_string(),
                    n => format!("policies: all {n} passed"),
                };
                spans.push(Span::styled(all, theme::fg(theme::GOOD)));
                spans
            } else {
                let mut spans = narration(model, ts, "▲", theme::WARN);
                let summary = encore_run_model::policy_summary(findings.len(), *blocking);
                spans.push(Span::styled(
                    format!("{}  ", summary.trim_start_matches("▲ ")),
                    theme::fg(theme::WARN),
                ));
                spans.push(Span::styled("p", theme::bold(theme::INK)));
                spans.push(Span::styled(" policies", theme::dim()));
                spans
            }
        }
        _ => return None,
    };
    // What is left is the run's narration.
    Some(FeedLine::under(Line::from(spans), 2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::*;
    use crate::event::*;
    use crate::view::tests::rows;
    use crossterm::event::KeyCode;
    use encore_run_model::TimeFmt;
    use ratatui::style::Modifier;

    /// The feed's rows, without the two bars.
    fn feed(model: &mut Model, height: u16) -> Vec<String> {
        let rows = rows(model, 110, height + 2);
        rows[..usize::from(height)].to_vec()
    }

    fn model() -> Model {
        Model::new(TimeFmt::utc())
    }

    fn log(svc: &str, level: LogLevel, msg: &str, fields: &[(&str, &str)], span: u64) -> RunEvent {
        RunEvent::Log(LogLine {
            service: svc.into(),
            level,
            message: msg.into(),
            fields: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            trace_id: String::new(),
            span_id: if span == 0 {
                String::new()
            } else {
                format!("{span:016x}")
            },
            logger: String::new(),
        })
    }

    fn call(id: u64, method: &str, path: &str, svc: &str, parent: u64) -> RunEvent {
        RunEvent::RequestStarted(RequestStart {
            id,
            source: ReqSource::Http,
            method: method.into(),
            path: path.into(),
            service: svc.into(),
            trace_id: format!("{parent:032x}"),
            span_id: format!("{id:016x}"),
            parent_span_id: format!("{parent:016x}"),
        })
    }

    #[test]
    fn a_request_is_a_row_with_what_it_caused_hanging_under_it() {
        let mut m = model();
        m.apply(at(204, start(1, "POST", "/orders", "orders")));
        m.apply(at(
            206,
            log(
                "orders",
                LogLevel::Info,
                "creating order",
                &[("user", "55")],
                1,
            ),
        ));
        m.apply(at(210, call(2, "POST", "/charge", "billing", 1)));
        m.apply(at(
            281,
            log("billing", LogLevel::Error, "insufficient funds", &[], 2),
        ));
        m.apply(at(281, end(2, 402, 71)));
        m.apply(at(
            290,
            log("orders", LogLevel::Error, "charge failed", &[], 1),
        ));
        m.apply(at(292, end(1, 500, 88)));
        assert_eq!(
            feed(&mut m, 6),
            [
                "▾ 12:04:31.204 POST   /orders                   ✗ 500    88ms  ████▍       orders",
                "    ├ INFO  creating order user=55",
                "    ├ CALL  billing  POST /charge  ✗ 402 71ms",
                "    │ └ ERROR billing  insufficient funds",
                "    └ ERROR charge failed",
                "",
            ]
        );
    }

    #[test]
    fn each_row_is_drawn_under_its_own_parent_whatever_arrived_in_between() {
        let db = |name: &str, svc: &str, state| {
            RunEvent::DatabaseState(DatabaseState {
                removed: false,
                name: name.into(),
                state,
                services: vec![svc.into()],
                detail: String::new(),
                duration_ms: 0,
                pending_migrations: Vec::new(),
                clickhouse: false,
            })
        };
        let mut m = model();
        m.apply(at(0, start(1, "GET", "/greetings", "typescript")));
        m.apply(at(5, call(2, "GET", "/go/", "go", 1)));
        m.apply(at(6, call(3, "GET", "/python/", "python", 1)));
        m.apply(at(
            10,
            db("typescript_db", "typescript", UnitState::Starting),
        ));
        m.apply(at(20, db("go_db", "go", UnitState::Starting)));
        m.apply(at(
            110,
            db("typescript_db", "typescript", UnitState::Active),
        ));
        m.apply(at(120, db("go_db", "go", UnitState::Active)));
        m.apply(at(
            130,
            log("go", LogLevel::Info, "loading greeting", &[], 2),
        ));
        m.apply(at(140, end(2, 200, 135)));
        m.apply(at(
            150,
            log("python", LogLevel::Info, "loaded greeting", &[], 3),
        ));
        m.apply(at(160, end(3, 200, 154)));
        m.apply(at(170, end(1, 200, 170)));
        assert_eq!(
            feed(&mut m, 9)[..7],
            [
                "▾ 12:04:31.000 GET    /greetings                  200   170ms  ████████▌   typescri…",
                "    ├ CALL  go  GET /go/  ✓ 200 135ms",
                "    │ ├ WAIT  for postgres database go_db  100ms",
                "    │ └ INFO  go  loading greeting",
                "    ├ CALL  python  GET /python/  ✓ 200 154ms",
                "    │ └ INFO  python  loaded greeting",
                "    └ WAIT  for postgres database typescript_db  100ms",
            ]
        );
    }

    #[test]
    fn a_raw_line_of_another_service_names_it() {
        let mut m = model();
        m.apply(at(0, start(1, "GET", "/greetings", "typescript")));
        m.apply(at(5, call(2, "GET", "/python/", "python", 1)));
        m.apply(at(
            8,
            RunEvent::Output(OutputChunk {
                unit: "python".into(),
                line: "GET / 200 OK".into(),
                is_stderr: false,
                build: false,
                notice: false,
            }),
        ));
        m.apply(at(10, end(2, 200, 5)));
        m.apply(at(12, end(1, 200, 12)));
        assert_eq!(
            feed(&mut m, 5)[1..3],
            [
                "    └ CALL  python  GET /python/  ✓ 200 5ms",
                "      └ python  GET / 200 OK",
            ]
        );
    }

    #[test]
    fn a_colored_line_shows_without_its_escapes() {
        let mut m = model();
        m.apply(at(0, start(1, "POST", "/repos", "codestream")));
        m.apply(at(
            2,
            RunEvent::Output(OutputChunk {
                unit: "codestream".into(),
                line: "\x1b[32m INFO\x1b[0m \x1b[3mrequest_id\x1b[0m\x1b[2m=\x1b[0m7fa3".into(),
                is_stderr: false,
                build: false,
                notice: false,
            }),
        ));
        m.apply(at(
            3,
            log(
                "codestream",
                LogLevel::Info,
                "\x1b[1mrecording\x1b[0m",
                &[("repo", "\x1b[2mrepo_1\x1b[0m")],
                1,
            ),
        ));
        m.apply(at(4, end(1, 200, 4)));
        assert_eq!(
            feed(&mut m, 3)[1..3],
            [
                "    ├  INFO request_id=7fa3",
                "    └ INFO  recording repo=repo_1",
            ]
        );
    }

    #[test]
    fn a_request_in_flight_shows_how_long_it_has_been() {
        let mut m = model();
        m.apply(at(0, start(1, "GET", "/orders/export.csv", "orders")));
        m.tick(T0 + 800);
        assert_eq!(
            feed(&mut m, 1),
            [
                "  12:04:31.000 GET    /orders/export.csv          ◍     800ms  ██████████  orders    in flight"
            ]
        );
        // And then it ends, in the same row.
        m.apply(at(8210, end(1, 200, 8210)));
        assert_eq!(
            feed(&mut m, 1),
            ["  12:04:31.000 GET    /orders/export.csv          200   8.21s  ██████████  orders"]
        );
    }

    #[test]
    fn statuses_read_at_a_glance() {
        let mut m = model();
        let mut delivery = start(1, "", "order-created", "email");
        if let RunEvent::RequestStarted(r) = &mut delivery {
            r.source = ReqSource::PubSub;
        }
        m.apply(at(0, delivery));
        m.apply(at(18, end(1, 200, 18)));
        m.apply(at(20, start(2, "GET", "/orders/1122", "orders")));
        m.apply(at(24, end(2, 404, 4)));
        m.apply(at(30, start(3, "GET", "/down", "orders")));
        m.apply(at(31, end(3, 0, 1)));
        let rows = feed(&mut m, 3);
        assert_eq!(
            rows,
            [
                "  12:04:31.000 PUBSUB order-created               ack    18ms  ▉           email",
                "  12:04:31.020 GET    /orders/1122                404     4ms  ▎           orders",
                "  12:04:31.030 GET    /down                     ✗ ---     1ms  ▏           orders",
            ]
        );
    }

    #[test]
    fn a_cold_start_shows_in_the_bar_and_under_the_request_it_held() {
        let mut m = model();
        m.apply(at(0, start(1, "POST", "/invoices", "billing")));
        m.apply(at(
            10,
            RunEvent::ServiceState(ServiceState {
                cause: Some(Cause {
                    request_id: Some(1),
                    text: String::new(),
                }),
                ..ServiceState::new("billing", UnitKind::Service, UnitState::Building)
            }),
        ));
        m.apply(at(
            1220,
            state("billing", UnitKind::Service, UnitState::Starting),
        ));
        m.apply(at(
            1400,
            log("billing", LogLevel::Info, "listening", &[], 0),
        ));
        m.apply(at(
            1630,
            RunEvent::ServiceState(ServiceState {
                port: Some(4103),
                ..ServiceState::new("billing", UnitKind::Service, UnitState::Active)
            }),
        ));
        m.apply(at(
            1700,
            log(
                "billing",
                LogLevel::Info,
                "invoice created",
                &[("id", "881")],
                1,
            ),
        ));
        m.apply(at(
            1930,
            RunEvent::RequestEnded(RequestEnd {
                id: 1,
                status: 201,
                duration_ms: 1930,
                held_ms: 1800,
                error: false,
            }),
        ));
        assert_eq!(
            feed(&mut m, 3),
            [
                "▾ 12:04:31.000 POST   /invoices                   201   1.93s  ▒▒▒▒▒▒▒▒▒█  billing   cold start 1.80s",
                "    ├ START svc billing  build 1.21s · listening :4103  1.62s   ⋯ 1 startup line z",
                "    └ INFO  invoice created id=881",
            ]
        );
    }

    #[test]
    fn a_database_starts_on_its_own_line_and_the_request_waits_for_it() {
        let db = |state, detail: &str| {
            RunEvent::DatabaseState(DatabaseState {
                removed: false,
                name: "orders".into(),
                state,
                services: vec!["orders".into()],
                detail: detail.into(),
                duration_ms: 0,
                pending_migrations: Vec::new(),
                clickhouse: false,
            })
        };
        let mut m = model();
        m.apply(at(0, start(1, "POST", "/orders", "orders")));
        m.apply(at(10, db(UnitState::Starting, "")));
        m.tick(T0 + 510);
        assert_eq!(
            feed(&mut m, 3),
            [
                "▾ 12:04:31.000 POST   /orders                     ◍     510ms  ██████████  orders    in flight",
                "    └ WAIT  for postgres database orders  ◍ 500ms",
                "  12:04:31.010 START postgres db orders  ◍ 500ms",
            ]
        );

        m.apply(at(
            200,
            db(UnitState::Active, "created · 3 migrations applied"),
        ));
        m.apply(at(250, end(1, 200, 250)));
        assert_eq!(
            feed(&mut m, 3),
            [
                "▾ 12:04:31.000 POST   /orders                     200   250ms  ██████████  orders",
                "    └ WAIT  for postgres database orders  190ms",
                "  12:04:31.010 START postgres db orders  created · 3 migrations applied  190ms",
            ]
        );
    }

    #[test]
    fn start_is_colored_by_how_the_start_went() {
        let db = |state, detail: &str| {
            RunEvent::DatabaseState(DatabaseState {
                removed: false,
                name: "url".into(),
                state,
                services: vec!["shortly".into()],
                detail: detail.into(),
                duration_ms: 0,
                pending_migrations: Vec::new(),
                clickhouse: false,
            })
        };
        // The color of `START` on each row it is on.
        let colors = |m: &mut Model| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 5)).unwrap();
            terminal.draw(|f| crate::view::render(f, m)).unwrap();
            let buf = terminal.backend().buffer().clone();
            (0..3)
                .filter_map(|y| {
                    let row: String = (0..110).map(|x| buf[(x, y)].symbol()).collect();
                    let x = row
                        .chars()
                        .collect::<Vec<_>>()
                        .windows(5)
                        .position(|w| w.iter().collect::<String>() == "START")?;
                    Some(buf[(x as u16, y)].fg)
                })
                .collect::<Vec<_>>()
        };
        let mut m = model();
        m.apply(at(10, db(UnitState::Starting, "")));
        m.apply(at(20, db(UnitState::Failed, "boom")));
        m.apply(at(400, db(UnitState::Starting, "")));
        assert_eq!(colors(&mut m), [theme::CRIT, theme::WARN]);

        m.apply(at(500, db(UnitState::Active, "created")));
        assert_eq!(colors(&mut m), [theme::CRIT, theme::GOOD]);
    }

    #[test]
    fn a_request_waits_through_every_attempt_at_starting_a_database_in_one_row() {
        let db = |state, detail: &str| {
            RunEvent::DatabaseState(DatabaseState {
                removed: false,
                name: "url".into(),
                state,
                services: vec!["shortly".into()],
                detail: detail.into(),
                duration_ms: 0,
                pending_migrations: Vec::new(),
                clickhouse: false,
            })
        };
        let mut m = model();
        m.apply(at(0, start(1, "GET", "/links/foo", "shortly")));
        m.apply(at(10, db(UnitState::Starting, "")));
        m.apply(at(20, db(UnitState::Failed, "boom")));
        m.apply(at(400, db(UnitState::Starting, "")));
        m.tick(T0 + 900);
        assert_eq!(
            feed(&mut m, 4),
            [
                "▾ 12:04:31.000 GET    /links/foo                  ◍     900ms  ██████████  shortly   in flight",
                "    └ WAIT  for postgres database url  ◍ 890ms",
                "  12:04:31.010 START postgres db url  failed  boom",
                "  12:04:31.400 START postgres db url  ◍ 500ms",
            ]
        );

        m.apply(at(1000, db(UnitState::Active, "migrated")));
        m.apply(at(1100, end(1, 200, 1100)));
        assert_eq!(
            feed(&mut m, 4),
            [
                "▾ 12:04:31.000 GET    /links/foo                  200   1.10s  ██████████  shortly",
                "    └ WAIT  for postgres database url  990ms",
                "  12:04:31.010 START postgres db url  failed  boom",
                "  12:04:31.400 START postgres db url  migrated  600ms",
            ]
        );
    }

    #[test]
    fn a_startup_is_one_line_with_its_output_inside() {
        let mut m = model();
        m.apply(at(
            0,
            state("users", UnitKind::Service, UnitState::Starting),
        ));
        for (i, line) in ["loading config", "listening on :4101"].iter().enumerate() {
            m.apply(at(
                100 + i as u64,
                RunEvent::Output(OutputChunk {
                    unit: "users".into(),
                    line: line.to_string(),
                    is_stderr: false,
                    build: false,
                    notice: false,
                }),
            ));
        }
        m.apply(at(
            900,
            RunEvent::ServiceState(ServiceState {
                port: Some(4101),
                ..ServiceState::new("users", UnitKind::Service, UnitState::Active)
            }),
        ));
        assert_eq!(
            feed(&mut m, 3),
            ["▸ 12:04:31.000 START svc users  900ms", "", ""]
        );

        // It is selected and unfolded like a request.
        m.on_key(code(KeyCode::Up));
        m.on_key(code(KeyCode::Right));
        assert_eq!(
            feed(&mut m, 3),
            [
                "▾ 12:04:31.000 START svc users  900ms",
                "    ├ loading config",
                "    └ listening on :4101",
            ]
        );
        m.on_key(code(KeyCode::Left));
        assert_eq!(feed(&mut m, 3)[1], "");
        m.on_key(code(KeyCode::Tab));
        assert_eq!(feed(&mut m, 3)[1], "    ├ loading config");
    }

    #[test]
    fn a_frontend_startup_says_frontend() {
        let mut m = model();
        m.apply(at(
            0,
            state("site", UnitKind::Frontend, UnitState::Starting),
        ));
        m.apply(at(
            300,
            state("site", UnitKind::Frontend, UnitState::Active),
        ));
        assert_eq!(
            feed(&mut m, 1),
            ["  12:04:31.000 START frontend site  300ms"]
        );
    }

    #[test]
    fn a_startup_with_a_warning_opens_unfolded() {
        let mut m = model();
        m.apply(at(
            0,
            state("users", UnitKind::Service, UnitState::Starting),
        ));
        m.apply(at(
            100,
            RunEvent::Output(OutputChunk {
                unit: "users".into(),
                line: "loading config".into(),
                is_stderr: false,
                build: false,
                notice: false,
            }),
        ));
        m.apply(at(
            300,
            log("users", LogLevel::Warn, "JWT_SECRET not set", &[], 0),
        ));
        m.apply(at(
            900,
            state("users", UnitKind::Service, UnitState::Active),
        ));
        // The warning is what a startup's output is read for.
        assert_eq!(
            feed(&mut m, 3),
            [
                "▾ 12:04:31.000 START svc users  900ms",
                "    ├ loading config",
                "    └ WARN  JWT_SECRET not set",
            ]
        );
    }

    #[test]
    fn a_failed_startup_says_only_that_it_failed() {
        let mut m = model();
        m.apply(at(
            0,
            state("reports", UnitKind::Service, UnitState::Starting),
        ));
        m.apply(at(
            100,
            RunEvent::Output(OutputChunk {
                unit: "reports".into(),
                line: "ModuleNotFoundError: No module named 'openpyxl'".into(),
                is_stderr: true,
                build: false,
                notice: false,
            }),
        ));
        m.apply(at(
            400,
            state("reports", UnitKind::Service, UnitState::Failed),
        ));
        m.apply(at(401, problem("startup/reports", "reports")));
        // The evidence is in the Errors view; the feed points there.
        assert_eq!(
            feed(&mut m, 3),
            [
                "▸ 12:04:31.000 START svc reports  failed after 400ms  e errors",
                "",
                "",
            ]
        );
    }

    #[test]
    fn a_reload_with_an_error_is_one_line_pointing_at_the_errors_view() {
        let mut m = model();
        let reload = |phase| RunEvent::Reload(Reload { id: 1, phase });
        m.apply(at(
            0,
            reload(ReloadPhase::Started {
                paths: vec!["email/subscriptions.py".into()],
            }),
        ));
        assert_eq!(
            feed(&mut m, 1),
            ["  12:04:31.000 • changed email/subscriptions.py · re-parsing…"]
        );
        m.apply(at(
            26,
            RunEvent::Diagnostic(Diagnostic {
                severity: Severity::Error,
                summary: "error[ENC0204]: unknown topic".into(),
                rendered: "error[ENC0204]: unknown topic\n  ┌─ email/subscriptions.py:12:30".into(),
                fatal: false,
            }),
        ));
        m.apply(at(
            27,
            reload(ReloadPhase::Ended {
                affected: vec![],
                frontends: 0,
                total: 4,
                errors: 1,
                frontends_changed: false,
            }),
        ));
        assert_eq!(
            feed(&mut m, 2),
            [
                "  12:04:31.000 ✗ changed email/subscriptions.py · 1 error — keeping the previous build running  e errors",
                "",
            ]
        );
    }

    /// A model that has seen a change to two files leave `orders` stale.
    fn after_a_clean_reload(watch: bool) -> Model {
        let mut m = model();
        m.info.watch = watch;
        let reload = |phase| RunEvent::Reload(Reload { id: 1, phase });
        m.apply(at(
            0,
            reload(ReloadPhase::Started {
                paths: vec!["a.go".into(), "b.go".into()],
            }),
        ));
        m.apply(at(
            17,
            reload(ReloadPhase::Ended {
                affected: vec!["orders".into()],
                frontends: 0,
                total: 4,
                errors: 0,
                frontends_changed: false,
            }),
        ));
        m
    }

    #[test]
    fn a_clean_reload_says_what_it_restarts() {
        // A run that follows changes asks for the rebuild as the change is
        // made, so what the change affects is what restarts.
        assert_eq!(
            feed(&mut after_a_clean_reload(true), 1),
            ["  12:04:31.000 • changed a.go +1 · restarting orders · 1 of 4 services"]
        );
    }

    #[test]
    fn a_run_that_does_not_follow_changes_says_what_a_reload_left_stale() {
        // Nothing asks for a rebuild: the service keeps the build it has.
        assert_eq!(
            feed(&mut after_a_clean_reload(false), 1),
            ["  12:04:31.000 • changed a.go +1 · stale: orders · 1 of 4 services"]
        );
    }

    #[test]
    fn a_reload_that_left_a_frontend_stale_counts_it_apart() {
        let mut m = model();
        let reload = |phase| RunEvent::Reload(Reload { id: 1, phase });
        m.apply(at(
            0,
            reload(ReloadPhase::Started {
                paths: vec!["web/encore.frontend.json".into()],
            }),
        ));
        m.apply(at(
            17,
            reload(ReloadPhase::Ended {
                affected: vec!["orders".into(), "web".into()],
                frontends: 1,
                total: 4,
                errors: 0,
                frontends_changed: false,
            }),
        ));
        assert_eq!(
            feed(&mut m, 1),
            [
                "  12:04:31.000 • changed web/encore.frontend.json · stale: orders, web · 1 of 4 services, 1 frontend"
            ]
        );
    }

    #[test]
    fn a_reload_that_left_nothing_stale_is_gone_once_it_ends() {
        let mut m = model();
        let reload = |phase| RunEvent::Reload(Reload { id: 1, phase });
        m.apply(at(
            0,
            reload(ReloadPhase::Started {
                paths: vec!["README.md".into()],
            }),
        ));
        assert_eq!(
            feed(&mut m, 1),
            ["  12:04:31.000 • changed README.md · re-parsing…"]
        );
        m.apply(at(
            17,
            reload(ReloadPhase::Ended {
                affected: vec![],
                frontends: 0,
                total: 4,
                errors: 0,
                frontends_changed: false,
            }),
        ));
        // As though it never happened: the feed is as empty as before it.
        assert_eq!(feed(&mut m, 1), ["  starting…"]);
    }

    #[test]
    fn a_reload_that_only_added_a_frontend_is_shown() {
        let mut m = model();
        m.info.watch = false;
        let reload = |phase| RunEvent::Reload(Reload { id: 1, phase });
        m.apply(at(
            0,
            reload(ReloadPhase::Started {
                paths: vec!["admin/encore.frontend.json".into()],
            }),
        ));
        m.apply(at(
            17,
            reload(ReloadPhase::Ended {
                affected: vec![],
                frontends: 0,
                total: 4,
                errors: 0,
                frontends_changed: true,
            }),
        ));
        assert_eq!(
            feed(&mut m, 1),
            [
                "  12:04:31.000 • changed admin/encore.frontend.json · frontends added or removed: applied on the next rebuild"
            ]
        );
    }

    #[test]
    fn a_reload_that_added_a_frontend_and_left_a_service_stale_says_both() {
        let mut m = model();
        m.info.watch = false;
        let reload = |phase| RunEvent::Reload(Reload { id: 1, phase });
        m.apply(at(
            0,
            reload(ReloadPhase::Started {
                paths: vec!["admin/encore.frontend.json".into()],
            }),
        ));
        m.apply(at(
            17,
            reload(ReloadPhase::Ended {
                affected: vec!["orders".into()],
                frontends: 0,
                total: 4,
                errors: 0,
                frontends_changed: true,
            }),
        ));
        // It wraps: the rows read as one.
        let shown: String = feed(&mut m, 2)
            .iter()
            .map(|row| row.trim())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            shown.ends_with("stale: orders · 1 of 4 services · frontends added or removed"),
            "{shown}"
        );
    }

    #[test]
    fn a_reload_that_cleared_a_policy_finding_is_shown() {
        let mut m = model();
        let report = |found: bool| {
            RunEvent::PolicyReport(PolicyReport {
                findings: found
                    .then(|| PolicyFinding {
                        related: Vec::new(),
                        label: String::new(),
                        kind: PolicyFindingKind::Violation,
                        blocking: true,
                        policy: "pci-writes".into(),
                        domain: String::new(),
                        subject: "resource_link:reports->postgres_database:ledger".into(),
                        message: "reports writes PCI data".into(),
                        rendered: String::new(),
                        file: "reports/api.ts".into(),
                        line: 6,
                    })
                    .into_iter()
                    .collect(),
                policies: 2,
            })
        };
        let reload = |phase| RunEvent::Reload(Reload { id: 1, phase });
        m.apply(at(0, report(true)));
        m.apply(at(
            10,
            reload(ReloadPhase::Started {
                paths: vec!["reports/api.ts".into()],
            }),
        ));
        m.apply(at(15, report(false)));
        m.apply(at(
            17,
            reload(ReloadPhase::Ended {
                affected: vec![],
                frontends: 0,
                total: 4,
                errors: 0,
                frontends_changed: false,
            }),
        ));
        let shown = feed(&mut m, 4).join("\n");
        assert!(shown.contains("changed reports/api.ts"), "{shown}");
    }

    #[test]
    fn a_long_quiet_stretch_is_marked_between_entries() {
        let mut m = model();
        m.apply(at(0, start(1, "GET", "/a", "users")));
        m.apply(at(5, end(1, 200, 5)));
        m.apply(at(210_005, start(2, "GET", "/b", "users")));
        m.apply(at(210_010, end(2, 200, 5)));
        let rows = feed(&mut m, 3);
        assert!(rows[0].contains("GET    /a"), "{}", rows[0]);
        assert!(
            rows[1].starts_with("───────────── 3m 30s quiet ────"),
            "{}",
            rows[1]
        );
        assert!(rows[2].contains("GET    /b"), "{}", rows[2]);
    }

    #[test]
    fn the_heading_escapes_controls_in_the_app_name() {
        let mut m = model();
        m.apply(at(
            0,
            RunEvent::Started(RunInfo {
                app: "café\x1b]0;title\x07\n\t\u{9b}".into(),
                ..RunInfo::default()
            }),
        ));
        assert_eq!(
            feed(&mut m, 3)[0],
            r"  ● café\u{1b}]0;title\u{7}\n\t\u{9b} is running  ·  watch off"
        );
    }

    #[test]
    fn the_runs_narration_is_quiet_by_default() {
        let mut m = model();
        m.apply(at(
            0,
            RunEvent::Started(RunInfo {
                app: "myapp".into(),
                namespace: "default".into(),
                watch: true,
                ..RunInfo::default()
            }),
        ));
        let narrate = |line: &str, is_stderr| {
            RunEvent::Output(OutputChunk {
                unit: String::new(),
                line: line.into(),
                is_stderr,
                build: false,
                notice: false,
            })
        };
        m.apply(at(1, narrate("proxy listening on 127.0.0.1:4100", false)));
        m.apply(at(2, narrate("warning: secret StripeKey is not set", true)));
        assert_eq!(
            feed(&mut m, 4),
            [
                "  ● myapp is running  ·  watching for changes",
                "",
                "  12:04:31.002 ▲ warning: secret StripeKey is not set",
                "",
            ]
        );
        // `everything` brings the routine lines back.
        for _ in 0..4 {
            m.on_key(key('f'));
        }
        // Marked as the run's own word, not as something that unfolds.
        assert_eq!(
            feed(&mut m, 4)[2],
            "  12:04:31.001 • proxy listening on 127.0.0.1:4100"
        );
    }

    #[test]
    fn the_feed_opens_with_the_databases_and_topics_the_run_reaches_elsewhere() {
        let mut m = model();
        m.apply(at(
            0,
            RunEvent::Started(RunInfo {
                app: "myapp".into(),
                proxy_url: "http://127.0.0.1:4000".into(),
                external_databases: vec![ExternalDatabase {
                    name: "users".into(),
                    server: "postgres://app@db.example.com:5432/users_prod".into(),
                    by: "the app's external databases for Local on the Encore Platform".into(),
                }],
                external_topics: vec![ExternalTopic {
                    name: "orders".into(),
                    broker: "nsq://localhost:4150".into(),
                    by: "[resources.pubsub]".into(),
                }],
                ..RunInfo::default()
            }),
        ));
        assert_eq!(
            feed(&mut m, 6),
            [
                "  ● myapp is running  ·  watch off",
                "",
                "  App:             http://127.0.0.1:4000/",
                "  Database users:  postgres://app@db.example.com:5432/users_prod",
                "  Topic orders:    nsq://localhost:4150",
                "",
            ]
        );
    }

    #[test]
    fn the_feed_opens_with_where_to_reach_the_run() {
        let mut m = model();
        m.apply(at(
            0,
            RunEvent::Started(RunInfo {
                app: "myapp".into(),
                proxy_url: "http://127.0.0.1:4000".into(),
                dashboard_url: "http://127.0.0.1:9400/myapp".into(),
                ..RunInfo::default()
            }),
        ));
        assert_eq!(
            feed(&mut m, 5),
            [
                "  ● myapp is running  ·  watch off",
                "",
                "  Dev Dashboard:  http://127.0.0.1:9400/myapp",
                "  App:            http://127.0.0.1:4000/",
                "",
            ]
        );

        // The gateways and frontends are known only once the app is parsed;
        // they join the summary rather than following it.
        m.apply(at(
            40,
            RunEvent::Gateways(Gateways {
                urls: vec![
                    ("admin".into(), "http://admin.localhost:4000".into()),
                    ("api".into(), "http://api.localhost:4000".into()),
                ],
                default_gateway: "api".into(),
            }),
        ));
        m.apply(at(
            45,
            RunEvent::ServiceState(ServiceState {
                url: Some("http://web.localhost:4000".into()),
                ..ServiceState::new("web", UnitKind::Frontend, UnitState::Inactive)
            }),
        ));
        m.apply(at(
            46,
            RunEvent::ServiceState(ServiceState {
                url: Some("http://docs.localhost:4000".into()),
                ..ServiceState::new("docs", UnitKind::Service, UnitState::Inactive)
            }),
        ));
        m.apply(at(50, start(1, "GET", "/a", "users")));
        assert_eq!(
            feed(&mut m, 10)[2..9],
            [
                "  Dev Dashboard:          http://127.0.0.1:9400/myapp",
                "  App:                    http://127.0.0.1:4000/",
                "  Gateway admin:          http://admin.localhost:4000",
                "  Gateway api (default):  http://api.localhost:4000",
                "  Frontend docs:          http://docs.localhost:4000",
                "  Frontend web:           http://web.localhost:4000",
                "",
            ]
        );
        assert!(feed(&mut m, 10)[9].contains("GET    /a"));
    }

    #[test]
    fn tab_hides_and_shows_the_selected_requests_logs() {
        let mut m = model();
        for id in [1, 2] {
            m.apply(at(id * 10, start(id, "GET", "/a", "users")));
            m.apply(at(
                id * 10 + 1,
                RunEvent::Log(LogLine {
                    service: "users".into(),
                    level: LogLevel::Info,
                    message: "hello".into(),
                    fields: vec![],
                    trace_id: String::new(),
                    span_id: format!("{id:016x}"),
                    logger: String::new(),
                }),
            ));
            m.apply(at(id * 10 + 2, end(id, 200, 2)));
        }
        assert_eq!(feed(&mut m, 4)[1], "    └ INFO  hello");

        // The newest request is selected first; only its logs go.
        m.on_key(code(KeyCode::Up));
        m.on_key(code(KeyCode::Tab));
        let rows = feed(&mut m, 4);
        assert_eq!(rows[1], "    └ INFO  hello");
        assert!(rows[0].starts_with("▾ 12:04:31.010"), "{}", rows[0]);
        assert!(rows[2].starts_with("▸ 12:04:31.020"), "{}", rows[2]);
        assert_eq!(rows[3], "");

        m.on_key(code(KeyCode::Tab));
        assert_eq!(feed(&mut m, 4)[3], "    └ INFO  hello");
    }

    #[test]
    fn lines_nothing_caused_stand_on_their_own() {
        let mut m = model();
        m.apply(at(
            0,
            log(
                "orders",
                LogLevel::Info,
                "cache warmed",
                &[("keys", "12")],
                0,
            ),
        ));
        m.apply(at(
            5,
            RunEvent::Output(OutputChunk {
                unit: "frontend:web".into(),
                line: "vite v5.4.0 ready in 312 ms".into(),
                is_stderr: false,
                build: false,
                notice: false,
            }),
        ));
        assert_eq!(
            feed(&mut m, 2),
            [
                "  12:04:31.000 INFO  orders    cache warmed keys=12",
                "  12:04:31.005 web      │ vite v5.4.0 ready in 312 ms",
            ]
        );
    }

    #[test]
    fn the_service_column_fits_the_longest_service_name() {
        let mut m = model();
        for name in ["axum_hello_world", "orders"] {
            m.apply(at(0, state(name, UnitKind::Service, UnitState::Active)));
        }
        for (i, svc) in ["axum_hello_world", "orders"].into_iter().enumerate() {
            m.apply(at(i as u64, log(svc, LogLevel::Info, "hi", &[], 0)));
        }
        assert_eq!(
            feed(&mut m, 2),
            [
                "  12:04:31.000 INFO  axum_hello_world hi",
                "  12:04:31.001 INFO  orders           hi",
            ]
        );
    }

    #[test]
    fn a_long_line_wraps_under_where_its_text_began() {
        let mut m = model();
        let long = "the quick brown fox jumps over the lazy dog ".repeat(3);
        m.apply(at(0, start(1, "GET", "/a", "users")));
        m.apply(at(1, log("users", LogLevel::Info, long.trim_end(), &[], 1)));
        m.apply(at(2, log("users", LogLevel::Info, "short", &[], 1)));
        m.apply(at(3, end(1, 200, 3)));
        m.apply(at(
            4,
            log("orders", LogLevel::Warn, long.trim_end(), &[], 0),
        ));
        assert_eq!(
            feed(&mut m, 7)[1..],
            [
                "    ├ INFO  the quick brown fox jumps over the lazy dog the quick brown fox jumps over the lazy dog the quick",
                "    │       brown fox jumps over the lazy dog",
                "    └ INFO  short",
                "  12:04:31.004 WARN  orders    the quick brown fox jumps over the lazy dog the quick brown fox jumps over the",
                "                               lazy dog the quick brown fox jumps over the lazy dog",
                "",
            ]
        );
        // The rows a request takes up scroll as one entry.
        assert_eq!(m.layout.spans[0], (0, 0, 4));
    }

    #[test]
    fn a_line_with_newlines_in_it_breaks_there() {
        let mut m = model();
        m.apply(at(
            0,
            log(
                "orders",
                LogLevel::Error,
                "boom\n  at handler (orders.ts:12)",
                &[],
                0,
            ),
        ));
        assert_eq!(
            feed(&mut m, 2),
            [
                "  12:04:31.000 ERROR orders    boom",
                "                                 at handler (orders.ts:12)",
            ]
        );
    }

    fn mouse(kind: crossterm::event::MouseEventKind, row: u16) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column: 10,
            row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    /// A click at `row`, `column`: the button down, and up again.
    fn click_at(m: &mut Model, row: u16, column: u16) -> Option<crate::app::Action> {
        use crossterm::event::{
            MouseButton,
            MouseEventKind::{Down, Up},
        };
        let at = |kind| crossterm::event::MouseEvent {
            column,
            ..mouse(kind, row)
        };
        assert_eq!(m.on_mouse(at(Down(MouseButton::Left))), None);
        m.on_mouse(at(Up(MouseButton::Left)))
    }

    fn click(m: &mut Model, row: u16) -> Option<crate::app::Action> {
        click_at(m, row, 10)
    }

    #[test]
    fn the_wheel_scrolls_the_feed_and_leaves_the_selection_where_it_is() {
        use crossterm::event::MouseEventKind::{ScrollDown, ScrollUp};
        let mut m = model();
        for id in 0..10 {
            m.apply(at(id * 10, start(id, "GET", &format!("/r{id}"), "users")));
            m.apply(at(id * 10 + 1, end(id, 200, 1)));
        }
        feed(&mut m, 4);
        m.on_key(code(KeyCode::Up));
        let selected = m.selected;
        assert!(feed(&mut m, 4)[3].contains("/r9"));

        m.on_mouse(mouse(ScrollUp, 0));
        assert_eq!(m.selected, selected);
        let rows = feed(&mut m, 4);
        assert!(rows[0].contains("/r3"), "{rows:#?}");
        assert!(rows[3].contains("/r6"), "{rows:#?}");

        // Back down to the bottom follows the tail again.
        m.on_mouse(mouse(ScrollDown, 0));
        assert!(m.following_tail());
        assert_eq!(m.selected, selected);
    }

    #[test]
    fn a_url_is_an_underlined_hyperlink_all_along_however_it_wraps() {
        let mut m = model();
        let url = format!("http://127.0.0.1:4000/{}", "x".repeat(100));
        m.apply(at(
            0,
            log(
                "orders",
                LogLevel::Info,
                &format!("listening on {url}."),
                &[],
                0,
            ),
        ));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 5)).unwrap();
        terminal
            .draw(|f| {
                crate::view::render(f, &mut m);
                crate::view::hyperlink(f.buffer_mut(), &m.layout.links);
            })
            .unwrap();
        let buf = terminal.backend().buffer().clone();

        // Broken over two rows, the whole URL on each.
        let links = m.layout.links.clone();
        assert_eq!(links.len(), 2, "{links:?}");
        assert!(links.iter().all(|l| l.url == url), "{links:?}");
        assert_eq!((links[0].row, links[1].row), (1, 2));
        let shown: usize = links.iter().map(|l| l.cols.len()).sum();
        assert_eq!(shown, url.len());

        let first = &buf[(links[0].cols.start, 1)];
        assert!(first.modifier.contains(Modifier::UNDERLINED));
        let symbol = first.symbol();
        assert!(symbol.starts_with("\x1b]8;id="), "{symbol:?}");
        assert!(
            symbol.ends_with(&format!(";{url}\x1b\\h\x1b]8;;\x1b\\")),
            "{symbol:?}"
        );
        // Not the full stop after it.
        let after = &buf[(links[1].cols.end, 2)];
        assert_eq!(after.symbol(), ".");
        assert!(!after.modifier.contains(Modifier::UNDERLINED));

        // A click on any of its rows opens all of it; one past it doesn't.
        let open = Some(crate::app::Action::Host(crate::event::TuiCommand::OpenUrl(
            url.clone(),
        )));
        assert_eq!(click_at(&mut m, 1, links[0].cols.start), open);
        assert_eq!(click_at(&mut m, 2, links[1].cols.end - 1), open);
        assert_eq!(click_at(&mut m, 2, links[1].cols.end), None);
    }

    #[test]
    fn a_drag_selects_text_and_copies_it() {
        use crossterm::event::{
            MouseButton,
            MouseEventKind::{Down, Drag, Up},
        };
        let mut m = model();
        for (i, msg) in ["first line", "second line"].into_iter().enumerate() {
            m.apply(at(i as u64, log("orders", LogLevel::Info, msg, &[], 0)));
        }
        let rows = feed(&mut m, 2);
        let col = rows[0].find("first").expect("drawn") as u16;
        let at = |kind, row, column| crossterm::event::MouseEvent {
            column,
            ..mouse(kind, row)
        };
        assert_eq!(m.on_mouse(at(Down(MouseButton::Left), 0, col + 6)), None);
        assert_eq!(m.on_mouse(at(Drag(MouseButton::Left), 1, col + 5)), None);
        // Shown as selected while dragged.
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(110, 4)).unwrap();
        terminal.draw(|f| crate::view::render(f, &mut m)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let selected = |x: u16, y: u16| {
            buf[(x, y)]
                .modifier
                .contains(ratatui::style::Modifier::REVERSED)
        };
        assert!(selected(col + 6, 0) && selected(0, 1) && selected(col + 5, 1));
        assert!(!selected(col + 5, 0) && !selected(col + 6, 1));

        let copied = m.on_mouse(at(Up(MouseButton::Left), 1, col + 5));
        let Some(crate::app::Action::Copy(text)) = copied else {
            panic!("copies: {copied:?}");
        };
        // Without the margin the second line starts with.
        assert!(text.starts_with("line\n12:04:31"), "{text:?}");
        assert!(text.ends_with("orders    second"), "{text:?}");
        // The selection stays until the next click, which selects nothing.
        assert!(m.drag.is_some());
        assert_eq!(click(&mut m, 0), None);
        assert!(m.drag.is_none());

        // Dragging backwards — both right-to-left on one line and bottom-to-top
        // across lines — copies the same text as dragging forwards.
        assert_eq!(m.on_mouse(at(Down(MouseButton::Left), 0, col + 9)), None);
        assert_eq!(m.on_mouse(at(Drag(MouseButton::Left), 0, col)), None);
        assert_eq!(
            m.on_mouse(at(Up(MouseButton::Left), 0, col)),
            Some(crate::app::Action::Copy("first line".into()))
        );

        assert_eq!(m.on_mouse(at(Down(MouseButton::Left), 1, col + 5)), None);
        assert_eq!(m.on_mouse(at(Drag(MouseButton::Left), 0, col + 6)), None);
        assert_eq!(
            m.on_mouse(at(Up(MouseButton::Left), 0, col + 6)),
            Some(crate::app::Action::Copy(text.clone()))
        );

        // Releasing outside the window (no Up event, only Moved upon return)
        // still copies the selection that was dragged.
        assert_eq!(m.on_mouse(at(Down(MouseButton::Left), 0, col + 9)), None);
        assert_eq!(m.on_mouse(at(Drag(MouseButton::Left), 0, col)), None);
        assert_eq!(
            m.on_mouse(at(crossterm::event::MouseEventKind::Moved, 1, 0)),
            Some(crate::app::Action::Copy("first line".into()))
        );
    }

    #[test]
    fn a_copy_leaves_out_the_tree_and_the_margins() {
        use crossterm::event::{
            MouseButton,
            MouseEventKind::{Down, Drag, Up},
        };
        let mut m = model();
        m.apply(at(10, start(1, "GET", "/a", "users")));
        let long = "word ".repeat(30);
        for (i, msg) in ["hello", long.trim_end()].into_iter().enumerate() {
            m.apply(at(
                11 + i as u64,
                RunEvent::Log(LogLine {
                    service: "users".into(),
                    level: LogLevel::Info,
                    message: msg.into(),
                    fields: vec![],
                    trace_id: String::new(),
                    span_id: format!("{:016x}", 1),
                    logger: String::new(),
                }),
            ));
        }
        m.apply(at(13, end(1, 200, 2)));
        let rows = feed(&mut m, 4);
        assert_eq!(rows[1], "    ├ INFO  hello");
        assert!(rows[2].starts_with("    └ INFO  word"), "{rows:#?}");
        assert!(rows[3].starts_with("            word"), "{rows:#?}");

        let at = |kind, row, column| crossterm::event::MouseEvent {
            column,
            ..mouse(kind, row)
        };
        m.on_mouse(at(Down(MouseButton::Left), 0, 0));
        m.on_mouse(at(Drag(MouseButton::Left), 3, 200));
        let copied = m.on_mouse(at(Up(MouseButton::Left), 3, 200));
        let Some(crate::app::Action::Copy(text)) = copied else {
            panic!("copies: {copied:?}");
        };
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text:?}");
        assert!(lines[0].starts_with("12:04:31.010 GET"), "{text:?}");
        assert_eq!(lines[1], "INFO  hello");
        assert!(lines[2].starts_with("INFO  word word"), "{text:?}");
        assert!(lines[3].starts_with("word word"), "{text:?}");
    }

    #[test]
    fn a_click_selects_a_request_and_a_second_click_on_its_header_folds_it() {
        let mut m = model();
        for id in [1, 2] {
            m.apply(at(id * 10, start(id, "GET", "/a", "users")));
            m.apply(at(
                id * 10 + 1,
                log("users", LogLevel::Info, "hello", &[], id),
            ));
            m.apply(at(id * 10 + 2, end(id, 200, 2)));
        }
        m.apply(at(
            40,
            RunEvent::Output(OutputChunk {
                unit: String::new(),
                line: "warning: secret StripeKey is not set".into(),
                is_stderr: true,
                build: false,
                notice: false,
            }),
        ));
        let rows = feed(&mut m, 5);
        assert!(rows[2].starts_with("▾ 12:04:31.020"), "{}", rows[2]);

        // Its log line is part of it too, but folds nothing.
        click(&mut m, 3);
        let second = m.selected;
        assert!(second.is_some());
        click(&mut m, 3);
        let rows = feed(&mut m, 5);
        assert!(rows[2].starts_with("▾ 12:04:31.020"), "{}", rows[2]);
        // Its header does.
        click(&mut m, 2);
        assert_eq!(m.selected, second);
        let rows = feed(&mut m, 5);
        assert!(rows[2].starts_with("▸ 12:04:31.020"), "{}", rows[2]);
        assert!(rows[3].contains("warning"), "{}", rows[3]);

        click(&mut m, 0);
        assert_ne!(m.selected, second);
        // A line that is nobody's to select changes nothing.
        let first = m.selected;
        click(&mut m, 3);
        assert_eq!(m.selected, first);
    }

    #[test]
    fn the_error_filter_keeps_only_what_failed() {
        let mut m = model();
        m.apply(at(0, start(1, "GET", "/ok", "orders")));
        m.apply(at(1, end(1, 200, 1)));
        m.apply(at(2, start(2, "GET", "/boom", "orders")));
        m.apply(at(3, end(2, 500, 1)));
        for _ in 0..3 {
            m.on_key(key('f'));
        }
        assert_eq!(m.filter_label(), "≥error");
        let rows = feed(&mut m, 2);
        assert!(rows[0].contains("/boom"), "{}", rows[0]);
        assert_eq!(rows[1], "");
    }

    #[test]
    fn the_selected_request_is_marked() {
        let mut m = model();
        m.apply(at(0, start(1, "GET", "/a", "users")));
        m.apply(at(5, end(1, 200, 5)));
        feed(&mut m, 2);
        m.on_key(code(KeyCode::Up));
        let rows = feed(&mut m, 2);
        assert!(rows[0].starts_with("▌ 12:04:31.000 GET"), "{}", rows[0]);
        assert!(rows[0].ends_with("users"), "{}", rows[0]);
    }

    #[test]
    fn the_bar_tells_fast_from_slow_and_never_vanishes() {
        let text = |ms| {
            bar(
                ms,
                Some(&ReqEnd {
                    status: 200,
                    dur_ms: ms,
                    ..Default::default()
                }),
            )
            .iter()
            .map(|s| s.content.to_string())
            .collect::<String>()
        };
        assert_eq!(text(0), "▏         ");
        assert_eq!(text(4), "▎         ");
        assert_eq!(text(88), "████▍     ");
        assert_eq!(text(5000), "██████████");
    }

    #[test]
    fn g_goes_back_to_the_tail_from_wherever_the_feed_was() {
        use crossterm::event::MouseEventKind::ScrollUp;
        let requests = |m: &mut Model, ids: std::ops::RangeInclusive<u64>| {
            for id in ids {
                m.apply(at(id * 10, start(id, "GET", "/a", "users")));
                // Every third one logs a line long enough to wrap.
                let msg = if id % 3 == 0 {
                    "word ".repeat(40)
                } else {
                    "hi".into()
                };
                m.apply(at(
                    id * 10 + 1,
                    RunEvent::Log(LogLine {
                        service: "users".into(),
                        level: LogLevel::Info,
                        message: msg,
                        fields: vec![],
                        trace_id: String::new(),
                        span_id: format!("{id:016x}"),
                        logger: String::new(),
                    }),
                ));
                m.apply(at(id * 10 + 2, end(id, 200, 2)));
            }
        };
        let mut tail = model();
        requests(&mut tail, 1..=40);
        let tail = rows(&mut tail, 110, 20);

        use crossterm::event::Event::{Key, Mouse};
        let key = |k| Key(code(k));
        for (name, moves) in [
            ("paged up", vec![key(KeyCode::PageUp), key(KeyCode::PageUp)]),
            ("selected", vec![key(KeyCode::Up), key(KeyCode::Up)]),
            (
                "selected and paged",
                vec![key(KeyCode::Up), key(KeyCode::PageUp)],
            ),
            ("wheeled up", vec![Mouse(mouse(ScrollUp, 3))]),
        ] {
            let mut m = model();
            requests(&mut m, 1..=30);
            rows(&mut m, 110, 20);
            for event in moves {
                match event {
                    Key(k) => drop(m.on_key(k)),
                    Mouse(e) => drop(m.on_mouse(e)),
                    _ => {}
                }
                rows(&mut m, 110, 20);
            }
            // More arrives while the feed is held where it is.
            requests(&mut m, 31..=40);
            rows(&mut m, 110, 20);
            m.on_key(code(KeyCode::Char('G')));
            assert_eq!(rows(&mut m, 110, 20), tail, "{name}");
        }
    }
}
