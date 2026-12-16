//! Rendering for the Run TUI. Pure presentation over [`Model`] state.
//!
//! The screen is a body, a status bar, and a key bar. The body is the request
//! **feed** — which opens with where to reach the run — unless the Errors view
//! or the trace inspector is up. The one-line status bar lists the services
//! that are running and counts what has gone wrong. While a database that is
//! up has migrations it hasn't applied, a banner above the body says so and
//! offers to apply them; while something breaks one of the app's policies,
//! another says that, and opens the Policies view.

mod errors;
mod feed;
mod inspector;
mod policies;

use std::num::NonZeroU16;
use std::ops::Range;

use ratatui::Frame;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use crate::app::{Link, Model, View};
use crate::event::UnitState;
use crate::theme;

/// Draws a full frame.
pub fn render(frame: &mut Frame, model: &mut Model) {
    let area = frame.area();
    let banner = u16::from(model.pending_migrations().next().is_some());
    let policy_banner = u16::from(!model.policy.findings.is_empty());
    let [top, policy_top, main, status, keys] = Layout::vertical([
        Constraint::Length(banner),
        Constraint::Length(policy_banner),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);

    // Only the feed has links; the views over it don't.
    model.layout.links.clear();
    if model.help {
        render_help(frame, model, main);
    } else {
        match model.view {
            View::Feed => feed::render(frame, model, main),
            View::Errors(_) => errors::render(frame, model, main),
            View::Inspector(_) => inspector::render(frame, model, main),
            View::Policies(_) => policies::render(frame, model, main),
        }
    }
    // After the body: laying the feed out starts the layout afresh.
    model.layout.banner = None;
    model.layout.policy_banner = None;
    if banner > 0 {
        render_banner(frame, model, top);
    }
    if policy_banner > 0 {
        render_policy_banner(frame, model, policy_top);
    }
    render_status_bar(frame, model, status);
    render_key_bar(frame, model, keys);
}

// ---- the banner -----------------------------------------------------------

/// The databases with migrations to apply, and a button that applies them:
/// `▲ 2 migrations pending  orders 4_add_email.up.sql, 5_index.up.sql   apply  m`.
fn render_banner(frame: &mut Frame, model: &mut Model, area: Rect) {
    let pending: Vec<_> = model.pending_migrations().collect();
    let count: usize = pending.iter().map(|db| db.pending.len()).sum();
    let noun = if count == 1 {
        "migration"
    } else {
        "migrations"
    };
    let mut left = vec![
        Span::styled(" ▲ ", theme::fg(theme::WARN)),
        Span::styled(format!("{count} {noun} pending"), theme::bold(theme::WARN)),
    ];
    for (i, db) in pending.iter().enumerate() {
        left.push(Span::styled(
            if i == 0 { "  " } else { " · " },
            theme::faint(),
        ));
        left.push(Span::styled(
            format!("{} ", crate::app::database_label(db.clickhouse, &db.name)),
            theme::bold(theme::INK),
        ));
        let files: Vec<String> = db
            .pending
            .iter()
            .map(|m| match m.filename.as_str() {
                "" => format!("{}_{}", m.number, m.description),
                file => file.to_string(),
            })
            .collect();
        left.push(Span::styled(files.join(", "), theme::dim()));
    }

    let applying = pending
        .iter()
        .all(|db| model.migrating.contains(&(db.clickhouse, db.name.clone())));
    let right = if applying {
        vec![Span::styled("applying… ", theme::fg(theme::WARN))]
    } else {
        vec![
            Span::styled(
                " apply ",
                Style::default()
                    .fg(theme::NOTICE_BG)
                    .bg(theme::WARN)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" m ", theme::bold(theme::INK)),
        ]
    };
    let right = Line::from(right);
    let right_width = right.width() as u16;
    let left_width = area.width.saturating_sub(right_width + 1);

    frame.render_widget(
        Paragraph::new(Line::from(clip(left, usize::from(left_width))))
            .style(Style::default().bg(theme::NOTICE_BG)),
        area,
    );
    let right_x = area.x + area.width.saturating_sub(right_width);
    frame.render_widget(
        Paragraph::new(right),
        Rect::new(right_x, area.y, right_width.min(area.width), 1),
    );
    model.layout.banner = Some(crate::app::Banner {
        row: area.y,
        // The button, not the key after it.
        button: (!applying).then(|| right_x..right_x + 7),
    });
}

/// What breaks the app's policies, and the key that shows it:
/// `▲ 2 policy findings, 1 blocking  pci-writes on resource_link:reports->…   view  p`.
fn render_policy_banner(frame: &mut Frame, model: &mut Model, area: Rect) {
    let report = &model.policy;
    let count = report.findings.len();
    let noun = if count == 1 {
        "policy finding"
    } else {
        "policy findings"
    };
    let mut headline = format!("{count} {noun}");
    match report.blocking() {
        0 => {}
        n => headline.push_str(&format!(", {n} blocking")),
    }
    let mut left = vec![
        Span::styled(" ▲ ", theme::fg(theme::WARN)),
        Span::styled(headline, theme::bold(theme::WARN)),
    ];
    // The first finding that would stop a deploy, or else the first.
    if let Some(first) = report
        .findings
        .iter()
        .find(|f| f.blocking)
        .or(report.findings.first())
    {
        let what = match (first.policy.as_str(), first.subject.as_str()) {
            ("", _) => first.message.clone(),
            (policy, "") => policy.to_string(),
            (policy, subject) => format!("{policy} on {subject}"),
        };
        left.push(Span::styled("  ", theme::faint()));
        left.push(Span::styled(what, theme::dim()));
    }
    let right = Line::from(if matches!(model.view, View::Policies(_)) {
        vec![
            Span::styled(" close ", theme::faint()),
            Span::styled(" p ", theme::bold(theme::INK)),
        ]
    } else {
        vec![
            Span::styled(
                " view ",
                Style::default()
                    .fg(theme::NOTICE_BG)
                    .bg(theme::WARN)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" p ", theme::bold(theme::INK)),
        ]
    });
    let right_width = right.width() as u16;
    let left_width = area.width.saturating_sub(right_width + 1);
    frame.render_widget(
        Paragraph::new(Line::from(clip(left, usize::from(left_width))))
            .style(Style::default().bg(theme::NOTICE_BG)),
        area,
    );
    let right_x = area.x + area.width.saturating_sub(right_width);
    frame.render_widget(
        Paragraph::new(right),
        Rect::new(right_x, area.y, right_width.min(area.width), 1),
    );
    model.layout.policy_banner = Some(area.y);
}

/// `spans` cut to `width` columns, with an ellipsis where they were cut.
fn clip(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let total: usize = spans.iter().map(Span::width).sum();
    if total <= width {
        return spans;
    }
    let mut room = width.saturating_sub(1);
    let mut out = Vec::new();
    for span in spans {
        if room == 0 {
            break;
        }
        let text: String = span.content.chars().take(room).collect();
        room -= text.chars().count();
        out.push(Span::styled(text, span.style));
    }
    out.push(Span::styled("…", theme::faint()));
    out
}

// ---- the status bar -------------------------------------------------------

/// The running services and their states as a space-separated list on the
/// left, reporting what it had to drop; what has gone wrong on the right.
fn render_status_bar(frame: &mut Frame, model: &Model, area: Rect) {
    let width = area.width as usize;
    let right = Line::from(trouble_spans(model));
    // On a bar too short for both, the services have it.
    let fits = right.width() * 2 <= width;
    let budget = if fits { width - right.width() } else { width };
    let line = Line::from(component_spans(model, budget));
    frame.render_widget(Paragraph::new(line), area);
    if fits {
        frame.render_widget(Paragraph::new(right).right_aligned(), area);
    }
}

/// How many requests have failed and how many problems are open, or nothing
/// when neither has happened.
fn trouble_spans(model: &Model) -> Vec<Span<'static>> {
    let mut right = Vec::new();
    if model.failed_requests > 0 {
        let noun = if model.failed_requests == 1 {
            "failed request"
        } else {
            "failed requests"
        };
        right.push(Span::styled(
            format!("  ✗ {} {noun}", model.failed_requests),
            theme::fg(theme::CRIT),
        ));
    }
    let open = model.open_problems().count();
    if open > 0 {
        right.push(Span::styled(
            if right.is_empty() { "  " } else { " · " },
            theme::faint(),
        ));
        let noun = if open == 1 { "error" } else { "errors" };
        right.push(Span::styled(
            format!("▲ {open} {noun}"),
            theme::fg(theme::WARN),
        ));
        right.push(Span::styled(" e", theme::bold(theme::INK)));
    }
    if !right.is_empty() {
        right.push(Span::raw(" "));
    }
    right
}

/// The running services as `<glyph> <name>` entries in as much of `budget` cells as fit.
fn component_spans(model: &Model, budget: usize) -> Vec<Span<'static>> {
    /// Room for the `+n` marker that stands in for what didn't fit.
    const MARKER: usize = 4;

    let entry = |name: &str, state| format!("{} {name}  ", theme::unit_glyph(state));
    let total: usize = 1 + model
        .components()
        .map(|(name, state)| entry(name, state).chars().count())
        .sum::<usize>();
    // Only give up room for the `+n` marker if the whole list can't fit anyway.
    let budget = if total <= budget {
        budget
    } else {
        budget.saturating_sub(MARKER)
    };

    let mut spans = vec![Span::raw(" ")];
    let mut used = 1;
    let mut dropped = 0;
    for (name, state) in model.components() {
        let width = entry(name, state).chars().count();
        if dropped > 0 || used + width > budget {
            // Once one entry doesn't fit, later ones are dropped too rather than
            // silently reordering the list to whatever happens to be short.
            dropped += 1;
            continue;
        }
        used += width;
        spans.push(Span::styled(
            format!("{} ", theme::unit_glyph(state)),
            theme::fg(theme::unit_color(state)),
        ));
        spans.push(Span::styled(
            format!("{name}  "),
            theme::fg(unit_name_color(state)),
        ));
    }
    if dropped > 0 {
        spans.push(Span::styled(format!("+{dropped}"), theme::faint()));
    } else if spans.len() == 1 && model.services.is_empty() && budget >= 11 {
        spans.push(Span::styled("starting…", theme::faint()));
    }
    spans
}

/// A unit's name stays quiet while it is healthy and speaks up when it isn't.
fn unit_name_color(state: UnitState) -> ratatui::style::Color {
    match state {
        UnitState::Active => theme::INK,
        UnitState::Inactive => theme::DIM,
        UnitState::Building | UnitState::Starting | UnitState::Reloading | UnitState::Stopping => {
            theme::WARN
        }
        UnitState::Failed => theme::CRIT,
    }
}

// ---- the key bar ----------------------------------------------------------

/// The shortcuts for the active view. Keep the common actions first so
/// the footer can show just those that fit alongside help and exit.
fn shortcuts(model: &Model) -> Vec<(&'static str, String)> {
    match &model.view {
        View::Feed => {
            let mut keys = vec![("↑↓", "select".into()), ("e", "errors".into())];
            let selected = model.selected_entry();
            if selected.is_some_and(|(_, entry)| entry.request().is_some()) {
                keys.push(("⏎", "trace".into()));
            }
            if !model.policy.findings.is_empty() {
                keys.push(("p", "policies".into()));
            }
            keys.push(("f", format!("filter · {}", model.filter_label())));
            if !model.following_tail() {
                keys.push(("G", "tail".into()));
            }
            keys.extend([
                ("tab", "expand or collapse selection".into()),
                ("← →", "collapse or expand".into()),
                ("z", "toggle startup output".into()),
                ("w", "warm cold services".into()),
                ("pgup pgdn", "scroll".into()),
                ("esc", "follow live activity".into()),
            ]);
            keys
        }
        View::Errors(view) => vec![
            ("esc", "feed".into()),
            ("↑↓", "select".into()),
            ("⏎", "open in editor".into()),
            ("r", "retry now".into()),
            ("c", "copy".into()),
            (
                "a",
                if view.show_resolved {
                    "hide resolved"
                } else {
                    "show resolved"
                }
                .into(),
            ),
            ("x", if view.expanded { "less" } else { "expand" }.into()),
        ],
        View::Policies(view) => vec![
            ("esc", "feed".into()),
            ("↑↓", "select".into()),
            ("⏎", "open in editor".into()),
            ("c", "copy".into()),
            ("x", if view.expanded { "less" } else { "expand" }.into()),
        ],
        View::Inspector(_) => vec![
            ("esc", "feed".into()),
            ("↑↓", "span".into()),
            ("r", "replay".into()),
            ("c", "copy as curl".into()),
            ("o", "open source".into()),
            ("⏎", "refetch".into()),
        ],
    }
}

fn render_help(frame: &mut Frame, model: &Model, area: Rect) {
    let mut keys = shortcuts(model);
    if !keys.iter().any(|(key, _)| *key == "p") {
        keys.push(("p", "policies".into()));
    }
    if model.pending_migrations().next().is_some() {
        keys.push(("m", "apply pending migrations".into()));
    }
    if model.opened {
        keys.push(("q", "keep running in the background".into()));
        keys.push(("Ctrl+C", "stop unless another client needs the app".into()));
    } else {
        keys.push(("q / Ctrl+C", "leave this app running".into()));
    }
    let mut lines = vec![
        Line::styled("  Keyboard shortcuts", theme::bold(theme::ACCENT)),
        Line::default(),
    ];
    lines.extend(keys.into_iter().map(|(key, label)| {
        Line::from(vec![
            Span::styled(format!("  {key:<12}"), theme::bold(theme::INK)),
            Span::styled(label, theme::ink()),
        ])
    }));
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_key_bar(frame: &mut Frame, model: &Model, area: Rect) {
    let mut left = vec![Span::raw(" ")];
    let mut keys = if model.help {
        Vec::new()
    } else {
        shortcuts(model)
    };
    keys.truncate(4);
    let mut fixed = if model.help {
        vec![("esc", "back")]
    } else {
        vec![("?", "help")]
    };
    if model.opened {
        fixed.extend([("q", "background"), ("^C", "stop")]);
    } else {
        fixed.push(("q / ^C", "leave running"));
    }
    // Budget the exit keys first. Omit whole hints on narrow terminals.
    let mut remaining = usize::from(area.width).saturating_sub(1);
    let width = |key: &str, label: &str| key.chars().count() + label.chars().count() + 3;
    while fixed.len() > 1
        && fixed
            .iter()
            .map(|(key, label)| width(key, label))
            .sum::<usize>()
            > remaining
    {
        fixed.remove(0);
    }
    for (key, label) in &fixed {
        remaining = remaining.saturating_sub(width(key, label));
    }
    keys.retain(|(key, label)| {
        let n = width(key, label);
        if n > remaining {
            return false;
        }
        remaining -= n;
        true
    });
    keys.extend(fixed.into_iter().map(|(k, l)| (k, l.into())));
    for (key, label) in keys {
        left.push(Span::styled(key, theme::bold(theme::INK)));
        left.push(Span::styled(format!(" {label}  "), theme::dim()));
    }
    // The left paragraph paints the whole bar's background; the right one then
    // writes over it, inheriting that background (its spans set only a color).
    frame.render_widget(
        Paragraph::new(Line::from(left)).style(Style::default().bg(theme::BAR_BG)),
        area,
    );
    if let Some(msg) = &model.status_msg {
        let right = Line::from(vec![
            Span::styled(format!(" {msg}"), theme::accent()),
            Span::raw(" "),
        ]);
        if right.width() < area.width as usize {
            frame.render_widget(Paragraph::new(right).right_aligned(), area);
        }
    }
}

// ---- helpers --------------------------------------------------------------

/// `s` cut to `max` characters, with an ellipsis if it was longer.
fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// `s` in exactly `width` characters: cut if longer, padded if shorter.
fn fit(s: &str, width: usize) -> String {
    format!("{:<width$}", truncate(s, width))
}

/// The tree drawing that leads each of a list of rows, given how deep each
/// sits: `├ ` for a row with siblings still to come, `└ ` for the last of
/// them, under a `│ ` for every ancestor that isn't finished yet.
fn tree(depths: &[usize]) -> Vec<String> {
    // Whether, after row `i`, another row at `level` comes before the tree
    // climbs back above that level.
    let continues = |i: usize, level: usize| {
        depths[i + 1..]
            .iter()
            .find(|&&d| d <= level)
            .is_some_and(|&d| d == level)
    };
    (0..depths.len())
        .map(|i| {
            let mut prefix: String = (0..depths[i])
                .map(|level| if continues(i, level) { "│ " } else { "  " })
                .collect();
            prefix.push_str(if continues(i, depths[i]) {
                "├ "
            } else {
                "└ "
            });
            prefix
        })
        .collect()
}

/// `line` with the characters in `cols` shown as selected.
fn highlight(line: Line<'static>, cols: std::ops::Range<usize>) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut at = 0;
    for span in line.spans {
        let len = span.content.chars().count();
        let (lo, hi) = (cols.start.clamp(at, at + len), cols.end.clamp(at, at + len));
        let part = |from: usize, to: usize| -> String {
            span.content
                .chars()
                .skip(from - at)
                .take(to - from)
                .collect()
        };
        for (from, to, selected) in [(at, lo, false), (lo, hi, true), (hi, at + len, false)] {
            if from < to {
                let style = if selected {
                    span.style.add_modifier(Modifier::REVERSED)
                } else {
                    span.style
                };
                spans.push(Span::styled(part(from, to), style));
            }
        }
        at += len;
    }
    Line { spans, ..line }
}

/// Makes each URL on screen a hyperlink (OSC 8) for the terminal to open on
/// cmd-click, since a plain click is the TUI's while it has the mouse. Done to the frame after it is drawn, so `render` stays
/// plain text. Every cell of a link is a link of its own, sharing an id so the
/// terminal treats them as one; a terminal that doesn't know OSC 8 ignores it.
/// A URL with a control character in it is left plain: written into the
/// escape sequence, it could end it and start a sequence of its own.
pub fn hyperlink(buf: &mut Buffer, links: &[Link]) {
    for link in links {
        if link.url.contains(char::is_control) {
            continue;
        }
        let id = link_id(&link.url);
        for x in link.cols.clone() {
            let Some(cell) = buf.cell_mut((x, link.row)) else {
                continue;
            };
            let width = Span::raw(cell.symbol()).width().clamp(1, 2) as u16;
            let width = NonZeroU16::new(width).expect("not zero");
            let symbol = format!(
                "\x1b]8;id={id};{}\x1b\\{}\x1b]8;;\x1b\\",
                link.url,
                cell.symbol()
            );
            cell.set_symbol(&symbol)
                .set_diff_option(CellDiffOption::ForcedWidth(width));
        }
    }
}

/// A short id for the hyperlink to `url` (FNV-1a), the same on every frame.
fn link_id(url: &str) -> String {
    let hash = url.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:x}")
}

/// Each `http://` or `https://` URL in `text`, with its byte offset: up to
/// the first space, quote or control character, less any punctuation that
/// ends a sentence.
fn urls(text: &str) -> Vec<(usize, &str)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(found) = ["http://", "https://"]
        .iter()
        .filter_map(|scheme| text[from..].find(scheme))
        .min()
    {
        let at = from + found;
        let len = text[at..]
            .find(|c: char| {
                c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '`' | '<' | '>')
            })
            .unwrap_or(text.len() - at);
        let url = text[at..at + len].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']']);
        if !url.ends_with("//") {
            out.push((at, url));
        }
        from = at + len;
    }
    out
}

/// `line` broken into rows of at most `width` characters, at a space where
/// there is one, and wherever its text has a newline. Every row after the
/// first is led by `hang`, so the text lines up under where it began; a screen
/// too narrow to spare that has the rows start at its edge. Each row keeps the
/// line's own style, and the URLs in it are underlined.
fn wrap(line: Line<'static>, width: usize, hang: &[Span<'static>]) -> Vec<Wrapped> {
    let mut cells: Vec<(char, Style)> = line
        .spans
        .iter()
        .flat_map(|span| span.content.chars().map(|c| (c, span.style)))
        .collect();
    // The URLs, as ranges of `cells`: found before the line is broken up, so
    // one broken across rows is still the whole URL on each.
    let text: String = cells.iter().map(|(c, _)| c).collect();
    let found: Vec<(Range<usize>, String)> = urls(&text)
        .into_iter()
        .map(|(at, url)| {
            let from = text[..at].chars().count();
            (from..from + url.chars().count(), url.to_string())
        })
        .collect();
    for (range, _) in &found {
        for cell in &mut cells[range.clone()] {
            cell.1 = cell.1.add_modifier(Modifier::UNDERLINED);
        }
    }
    let hang_width: usize = hang.iter().map(|s| s.content.chars().count()).sum();
    let hang = if hang_width + 10 > width { &[] } else { hang };
    let hang_width = if hang.is_empty() { 0 } else { hang_width };

    // The rows, as ranges of `cells`.
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < cells.len() {
        let first = ranges.is_empty();
        let room = if first { width } else { width - hang_width }.max(1);
        let limit = (start + room).min(cells.len());
        if let Some(nl) = cells[start..limit].iter().position(|(c, _)| *c == '\n') {
            ranges.push(start..start + nl);
            start += nl + 1;
            continue;
        }
        if limit == cells.len() {
            ranges.push(start..limit);
            break;
        }
        let end = if matches!(cells[limit].0, ' ' | '\n') {
            limit
        } else {
            // The last space that leaves more on the row than what leads it;
            // a word too long for a row is cut where the row ends.
            let lead = if first { hang_width } else { 0 };
            cells[start..limit]
                .iter()
                .rposition(|(c, _)| *c == ' ')
                .filter(|&at| at > lead)
                .map_or(limit, |at| start + at)
        };
        ranges.push(start..end);
        start = end;
        if cells.get(start).is_some_and(|(c, _)| *c == '\n') {
            start += 1;
        } else {
            while cells.get(start).is_some_and(|(c, _)| *c == ' ') {
                start += 1;
            }
        }
    }
    if ranges.is_empty() {
        ranges.push(0..0);
    }

    ranges
        .into_iter()
        .enumerate()
        .map(|(i, range)| {
            let lead = if i == 0 { 0 } else { hang_width };
            let mut spans: Vec<Span<'static>> = if i == 0 { Vec::new() } else { hang.to_vec() };
            for &(c, style) in &cells[range.clone()] {
                match spans.last_mut() {
                    Some(last) if last.style == style => last.content.to_mut().push(c),
                    _ => spans.push(Span::styled(c.to_string(), style)),
                }
            }
            let links = found
                .iter()
                .filter_map(|(url_range, url)| {
                    let from = url_range.start.max(range.start);
                    let to = url_range.end.min(range.end);
                    let col = lead + from.checked_sub(range.start)?;
                    (from < to).then(|| (col..col + (to - from), url.clone()))
                })
                .collect();
            Wrapped {
                line: Line::from(spans).style(line.style),
                lead,
                links,
            }
        })
        .collect()
}

/// A row of a line [`wrap`] broke up, and the URLs on it.
struct Wrapped {
    line: Line<'static>,
    /// How many columns the hang leading it takes up: none on the first row.
    lead: usize,
    /// The columns each URL takes up on the row, and the whole URL, though
    /// the row may show only part of it.
    links: Vec<(Range<usize>, String)>,
}

/// A horizontal rule across `width` cells.
fn rule(width: usize) -> Line<'static> {
    Line::from(Span::styled("─".repeat(width), theme::line()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::app::tests::*;
    use crate::event::*;
    use encore_run_model::TimeFmt;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    /// Renders one frame and returns its rows as right-trimmed text.
    pub(crate) fn rows(model: &mut Model, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| render(f, model)).unwrap();
        let buf = terminal.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    pub(crate) fn infra(kind: InfraKind, endpoint: &str, children: &[(&str, &str)]) -> RunEvent {
        RunEvent::InfraState(InfraState {
            kind,
            state: UnitState::Active,
            endpoint: Some(endpoint.into()),
            children: (!children.is_empty()).then(|| {
                children
                    .iter()
                    .map(|(name, status)| InfraChild {
                        name: name.to_string(),
                        status: status.to_string(),
                    })
                    .collect()
            }),
        })
    }

    pub(crate) fn service(name: &str, lang: &str, port: u16, state: UnitState) -> RunEvent {
        RunEvent::ServiceState(ServiceState {
            port: Some(port),
            lang: lang.into(),
            ..ServiceState::new(name, UnitKind::Service, state)
        })
    }

    /// A run with a bit of everything: units in several states, a gateway, a
    /// failed request with a log under it, and an open problem.
    pub(crate) fn populated() -> Model {
        let mut m = Model::new(TimeFmt::utc());
        m.apply(at(
            0,
            RunEvent::Started(RunInfo {
                app: "myapp".into(),
                namespace: "default".into(),
                watch: true,
                proxy_url: "http://127.0.0.1:4000".into(),
                dashboard_url: "http://127.0.0.1:9400/myapp".into(),
                external_databases: Vec::new(),
                external_topics: Vec::new(),
            }),
        ));
        m.apply(at(1, infra(InfraKind::Sql, "127.0.0.1:5432", &[])));
        m.apply(at(
            1,
            infra(
                InfraKind::PubSub,
                "127.0.0.1:4150",
                &[("email", "order-created · 0 pending")],
            ),
        ));
        m.apply(at(2, service("users", "ts", 4101, UnitState::Active)));
        m.apply(at(2, service("orders", "go", 4102, UnitState::Active)));
        m.apply(at(2, service("billing", "rs", 4103, UnitState::Failed)));
        m.apply(at(
            3,
            RunEvent::Gateways(Gateways {
                urls: vec![("api".into(), "http://localhost:4000".into())],
                default_gateway: "api".into(),
            }),
        ));
        m.apply(at(204, start(1, "POST", "/orders", "orders")));
        m.apply(at(
            206,
            RunEvent::Log(LogLine {
                service: "orders".into(),
                level: LogLevel::Error,
                message: "insufficient funds".into(),
                fields: vec![("user".into(), "55".into())],
                trace_id: String::new(),
                span_id: format!("{:016x}", 1),
                logger: String::new(),
            }),
        ));
        m.apply(at(292, end(1, 500, 88)));
        m.apply(at(300, problem("startup/billing", "billing")));
        m
    }

    #[test]
    fn the_feed_opens_with_where_to_reach_the_run_however_wide_the_screen() {
        for width in [100, 160] {
            let rows = rows(&mut populated(), width, 12);
            assert_eq!(rows[0], "  ● myapp is running  ·  watching for changes");
            assert_eq!(rows[2], "  Dev Dashboard:  http://127.0.0.1:9400/myapp");
            assert_eq!(rows[3], "  App:            http://127.0.0.1:4000/");
            assert!(
                rows.iter()
                    .any(|r| r.starts_with("▾ 12:04:31.204 POST   /orders")),
                "{rows:#?}"
            );
            // The services on the left of the status bar, what went wrong on the right.
            assert!(
                rows[10].starts_with(" ✗ billing  ● orders  ● users"),
                "{}",
                rows[10]
            );
            assert!(
                rows[10].ends_with("✗ 1 failed request · ▲ 1 error e"),
                "{}",
                rows[10]
            );
            assert!(
                rows[11].contains("? help  q background  ^C stop"),
                "{}",
                rows[11]
            );
        }
    }

    #[test]
    fn joining_a_run_and_the_help_screen_explain_how_to_leave() {
        let mut m = populated();
        m.opened = false;
        let screen = rows(&mut m, 80, 16);
        assert!(screen[0].contains("myapp is already running"));
        assert!(screen[15].contains("q / ^C leave running"));
        m.help = true;
        let help = rows(&mut m, 80, 24);
        assert!(help.iter().any(|s| s.contains("warm cold services")));
        assert!(help.iter().any(|s| s.contains("leave this app running")));
        m.help = false;
        m.opened = true;
        assert!(rows(&mut m, 28, 8)[7].contains("q background  ^C stop"));
    }

    #[test]
    fn the_status_bar_lists_services_that_are_running_and_no_infra() {
        let mut m = populated();
        m.apply(at(
            400,
            RunEvent::ServiceState(ServiceState::new(
                "reports",
                UnitKind::Service,
                UnitState::Inactive,
            )),
        ));
        m.apply(at(
            400,
            RunEvent::ServiceState(ServiceState::new(
                "web",
                UnitKind::Frontend,
                UnitState::Starting,
            )),
        ));
        let rows = rows(&mut m, 100, 10);
        assert!(
            rows[8].starts_with(" ✗ billing  ● orders  ● users  ◍ web  "),
            "{}",
            rows[8]
        );
    }

    #[test]
    fn a_narrow_status_bar_counts_what_it_dropped() {
        let rows = rows(&mut populated(), 22, 6);
        assert_eq!(rows[4], " ✗ billing  +2");
    }

    #[test]
    fn a_transient_note_shows_at_the_right_of_the_key_bar() {
        let mut m = populated();
        m.status_msg = Some("stopping…".into());
        let rows = rows(&mut m, 130, 6);
        assert!(rows[5].ends_with("stopping…"), "{}", rows[5]);
    }

    /// `users` up, with migrations 4 and 5 on disk that it hasn't applied.
    fn with_pending_migrations() -> Model {
        let mut m = Model::new(TimeFmt::utc());
        let migration = |number: u64, description: &str| Migration {
            number,
            filename: format!("{number}_{description}.up.sql"),
            description: description.into(),
        };
        m.apply(at(
            0,
            RunEvent::DatabaseState(DatabaseState {
                removed: false,
                name: "users".into(),
                state: UnitState::Active,
                services: vec!["users".into()],
                detail: "migrated".into(),
                duration_ms: 0,
                pending_migrations: vec![migration(4, "add_email"), migration(5, "index")],
                clickhouse: false,
            }),
        ));
        m
    }

    fn database(m: &mut Model, state: UnitState) {
        m.apply(at(
            10,
            RunEvent::DatabaseState(DatabaseState {
                removed: false,
                name: "users".into(),
                state,
                services: vec!["users".into()],
                detail: String::new(),
                duration_ms: 0,
                pending_migrations: Vec::new(),
                clickhouse: false,
            }),
        ));
    }

    fn release(m: &mut Model, row: u16, column: u16) -> Option<crate::app::Action> {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let at = |kind| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            m.on_mouse(at(MouseEventKind::Down(MouseButton::Left))),
            None
        );
        m.on_mouse(at(MouseEventKind::Up(MouseButton::Left)))
    }

    fn migrate_users() -> Option<crate::app::Action> {
        Some(crate::app::Action::Host(TuiCommand::Run(
            Command::Migrate {
                databases: vec!["users".into()],
                clickhouse_databases: Vec::new(),
            },
        )))
    }

    #[test]
    fn pending_migrations_put_a_banner_over_the_screen() {
        let mut m = with_pending_migrations();
        let shown = rows(&mut m, 90, 5);
        assert_eq!(
            shown[0],
            " ▲ 2 migrations pending  users 4_add_email.up.sql, 5_index.up.sql                apply  m"
        );
        // Every view has it.
        m.on_key(key('e'));
        assert!(rows(&mut m, 90, 5)[0].starts_with(" ▲ 2 migrations pending"));
    }

    #[test]
    fn a_narrow_banner_keeps_its_button() {
        let mut m = with_pending_migrations();
        let shown = rows(&mut m, 40, 5);
        assert_eq!(shown[0], " ▲ 2 migrations pending  use…  apply  m");
    }

    #[test]
    fn m_or_the_button_applies_them() {
        let mut m = with_pending_migrations();
        assert_eq!(m.on_key(key('m')), migrate_users());

        let mut m = with_pending_migrations();
        rows(&mut m, 90, 5);
        // Beside the button is no button.
        assert_eq!(release(&mut m, 0, 40), None);
        assert_eq!(release(&mut m, 0, 82), migrate_users());
    }

    #[test]
    fn dragging_up_into_a_banner_still_copies_the_selection() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let mut m = with_pending_migrations();
        m.apply(at(
            1,
            RunEvent::Log(LogLine {
                service: "orders".into(),
                level: LogLevel::Info,
                message: "hello world".into(),
                fields: Vec::new(),
                trace_id: String::new(),
                span_id: String::new(),
                logger: String::new(),
            }),
        ));
        let shown = rows(&mut m, 90, 6);
        let col = shown[1].find("hello").expect("drawn") as u16;
        let mouse = |kind, row, column| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            m.on_mouse(mouse(MouseEventKind::Down(MouseButton::Left), 1, col + 10)),
            None
        );
        assert_eq!(
            m.on_mouse(mouse(MouseEventKind::Drag(MouseButton::Left), 0, col)),
            None
        );
        assert_eq!(
            m.on_mouse(mouse(MouseEventKind::Up(MouseButton::Left), 0, col)),
            Some(crate::app::Action::Copy("hello world".into()))
        );
    }

    #[test]
    fn while_they_are_applied_the_banner_says_so_until_the_database_restarts() {
        let mut m = with_pending_migrations();
        m.on_key(key('m'));
        let shown = rows(&mut m, 90, 5);
        assert!(shown[0].ends_with("applying…"), "{}", shown[0]);
        // Asking again doesn't ask twice.
        assert_eq!(m.on_key(key('m')), None);
        assert_eq!(release(&mut m, 0, 82), None);

        database(&mut m, UnitState::Starting);
        rows(&mut m, 90, 5);
        assert_eq!(m.layout.banner, None);
        database(&mut m, UnitState::Active);
        rows(&mut m, 90, 5);
        assert_eq!(m.layout.banner, None);
        assert_eq!(m.on_key(key('m')), None);
        assert_eq!(m.status_msg.as_deref(), Some("no pending migrations"));
    }

    #[test]
    fn migrations_the_run_would_not_apply_can_be_asked_for_again() {
        let mut m = with_pending_migrations();
        m.on_key(key('m'));
        m.apply(at(
            10,
            RunEvent::MigrateFailed {
                database: "users".into(),
                error: "the app does not parse".into(),
                clickhouse: false,
            },
        ));
        assert_eq!(
            m.status_msg.as_deref(),
            Some("failed to apply migrations for users: the app does not parse")
        );
        let shown = rows(&mut m, 90, 5);
        assert!(shown[0].ends_with("apply  m"), "{}", shown[0]);
        assert_eq!(m.on_key(key('m')), migrate_users());
    }

    /// [`with_pending_migrations`], and a ClickHouse database `users` up with
    /// migration 2 on disk that it hasn't applied.
    fn with_pending_clickhouse_migrations() -> Model {
        let mut m = with_pending_migrations();
        m.apply(at(
            1,
            RunEvent::DatabaseState(DatabaseState {
                removed: false,
                name: "users".into(),
                state: UnitState::Active,
                services: vec!["users".into()],
                detail: "migrated".into(),
                duration_ms: 0,
                pending_migrations: vec![Migration {
                    number: 2,
                    filename: "2_events.up.sql".into(),
                    description: "events".into(),
                }],
                clickhouse: true,
            }),
        ));
        m
    }

    #[test]
    fn clickhouse_migrations_are_applied_beside_postgres_ones() {
        let mut m = with_pending_clickhouse_migrations();
        let shown = rows(&mut m, 120, 5);
        assert!(
            shown[0].starts_with(
                " ▲ 3 migrations pending  users 4_add_email.up.sql, 5_index.up.sql · clickhouse users 2_events.up.sql"
            ),
            "{}",
            shown[0]
        );
        assert_eq!(
            m.on_key(key('m')),
            Some(crate::app::Action::Host(TuiCommand::Run(
                Command::Migrate {
                    databases: vec!["users".into()],
                    clickhouse_databases: vec!["users".into()],
                }
            )))
        );
        assert!(rows(&mut m, 120, 5)[0].ends_with("applying…"));

        // The ClickHouse one fails; the Postgres one is still applying.
        m.apply(at(
            10,
            RunEvent::MigrateFailed {
                database: "users".into(),
                error: "migration 2_events.up.sql failed".into(),
                clickhouse: true,
            },
        ));
        assert_eq!(
            m.status_msg.as_deref(),
            Some(
                "failed to apply migrations for clickhouse users: migration 2_events.up.sql failed"
            )
        );
        assert_eq!(
            m.on_key(key('m')),
            Some(crate::app::Action::Host(TuiCommand::Run(
                Command::Migrate {
                    databases: Vec::new(),
                    clickhouse_databases: vec!["users".into()],
                }
            )))
        );

        // Applied, it starts again with none pending, and the Postgres one's
        // state leaves it be.
        database(&mut m, UnitState::Active);
        m.apply(at(
            20,
            RunEvent::DatabaseState(DatabaseState {
                removed: false,
                name: "users".into(),
                state: UnitState::Active,
                services: vec!["users".into()],
                detail: "migrated".into(),
                duration_ms: 0,
                pending_migrations: Vec::new(),
                clickhouse: true,
            }),
        ));
        rows(&mut m, 120, 5);
        assert_eq!(m.layout.banner, None);
        assert!(m.migrating.is_empty());
    }

    #[test]
    fn before_anything_starts_the_screen_says_so() {
        let mut m = Model::new(TimeFmt::utc());
        let rows = rows(&mut m, 60, 5);
        assert_eq!(rows[0], "  starting…");
        assert_eq!(rows[3], " starting…");
    }

    #[test]
    #[ignore = "prints a frame for eyeballing: cargo test -p encore-run-tui eyeball -- --ignored --nocapture"]
    fn eyeball() {
        let mut m = populated();
        m.apply(at(
            400,
            RunEvent::Stats(vec![
                UnitStats {
                    name: "users".into(),
                    cpu_pct: 2.1,
                    mem_bytes: 84 << 20,
                },
                UnitStats {
                    name: "orders".into(),
                    cpu_pct: 0.8,
                    mem_bytes: 31 << 20,
                },
            ]),
        ));
        m.apply(at(500, start(2, "GET", "/users/me", "users")));
        m.apply(at(512, end(2, 200, 12)));
        m.apply(at(600, start(3, "GET", "/orders/export.csv", "orders")));
        m.tick(T0 + 1400);
        for row in rows(&mut m, 150, 20) {
            println!("{row}");
        }
        m.on_key(key('e'));
        for row in rows(&mut m, 150, 20) {
            println!("{row}");
        }
    }

    #[test]
    fn a_tree_closes_each_branch_at_its_last_row() {
        // a, a's two children (the second with a child of its own), then b.
        assert_eq!(
            tree(&[0, 1, 1, 2, 0]),
            ["├ ", "│ ├ ", "│ └ ", "│   └ ", "└ "]
        );
        // The last row of all can be deep.
        assert_eq!(tree(&[0, 0, 1]), ["├ ", "└ ", "  └ "]);
    }

    #[test]
    fn a_url_ends_at_a_control_character() {
        let text = "see http://localhost:4000/x\x1b]0;owned\x07 now";
        assert_eq!(urls(text), [(4, "http://localhost:4000/x")]);
    }

    #[test]
    fn a_link_with_a_control_character_is_left_plain() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 1));
        buf.set_string(0, 0, "abcd", Style::default());
        let link = |url: &str| Link {
            row: 0,
            cols: 0..4,
            url: url.into(),
        };
        hyperlink(&mut buf, &[link("http://a/\x1b]0;owned\x07")]);
        assert_eq!(buf[(0, 0)].symbol(), "a");
        hyperlink(&mut buf, &[link("http://a/")]);
        assert!(buf[(0, 0)].symbol().starts_with("\x1b]8;"));
    }

    #[test]
    fn fit_pads_and_cuts_to_the_exact_width() {
        assert_eq!(fit("users", 8), "users   ");
        assert_eq!(fit("a-very-long-name", 8), "a-very-…");
    }
}
