//! The Errors view: what is wrong with the run, and the evidence.
//!
//! The feed says only *that* something failed — one line, which then scrolls
//! away. A problem stays wrong until it is fixed, so it is kept here: the open
//! problems as a list, and the selected one explained underneath with the
//! command that failed and what it wrote.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{fit, rule, truncate};
use crate::app::{Model, ProblemItem, View};
use crate::event::ProblemKind;
use crate::theme;

/// How many of the evidence's last lines are shown before it is expanded.
const TAIL: usize = 12;

pub(super) fn render(frame: &mut Frame, model: &Model, area: Rect) {
    let View::Errors(view) = &model.view else {
        return;
    };
    let width = area.width as usize;
    let listed = model.listed_problems(view.show_resolved);
    let open = model.open_problems().count();
    let resolved = model.problems.len() - open;

    let mut summary = match open {
        0 => "no errors".to_string(),
        n => format!("{n} open"),
    };
    if resolved > 0 {
        summary.push_str(&format!(" · {resolved} resolved this run"));
    }
    let mut lines = vec![
        Line::from(vec![
            Span::styled("ERRORS", theme::bold(theme::CRIT)),
            Span::styled(format!("  {summary}"), theme::faint()),
        ]),
        Line::default(),
    ];

    if listed.is_empty() {
        let hint = if resolved > 0 {
            "  No open errors. Press a to show resolved errors."
        } else {
            "  No errors."
        };
        lines.push(Line::from(Span::styled(hint, theme::dim())));
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let selected = view.selected.min(listed.len() - 1);
    for (i, item) in listed.iter().enumerate() {
        lines.push(list_row(model, item, i == selected, width));
    }
    lines.push(rule(width));
    lines.extend(detail(
        model,
        listed[selected],
        view.expanded,
        area.height as usize - lines.len().min(area.height as usize),
    ));
    frame.render_widget(Paragraph::new(lines), area);
}

/// One problem in the list: state, unit, kind, summary, and when.
fn list_row(model: &Model, item: &ProblemItem, selected: bool, width: usize) -> Line<'static> {
    let p = &item.problem;
    let resolved = item.resolved_ms.is_some();
    let (glyph, color) = match (resolved, p.previous_build) {
        (true, _) => ("✓", theme::GOOD),
        (false, true) => ("▲", theme::WARN),
        (false, false) => ("✗", theme::CRIT),
    };
    let when = match item.resolved_ms {
        Some(at) => format!("{} → {}", model.time.hms(item.since_ms), model.time.hms(at)),
        None => {
            let mut when = model.time.hms(item.since_ms);
            if p.attempts > 1 {
                when.push_str(&format!(" · {} attempts", p.attempts));
            }
            if p.previous_build {
                when.push_str(" · serving old build");
            }
            when
        }
    };
    let unit = subject(p);
    // The summary takes what the fixed columns leave.
    let fixed = 2 + 2 + 10 + 9 + 2 + when.chars().count();
    let room = width.saturating_sub(fixed).max(10);
    let text = if resolved {
        theme::faint()
    } else {
        theme::ink()
    };
    let line = Line::from(vec![
        Span::styled(if selected { "▌ " } else { "  " }, theme::accent()),
        Span::styled(format!("{glyph} "), theme::fg(color)),
        Span::styled(
            fit(unit, 10),
            if resolved {
                theme::faint()
            } else if selected {
                theme::bold(theme::WHITE)
            } else {
                theme::bold(theme::INK)
            },
        ),
        Span::styled(
            fit(p.kind.label(), 9),
            if resolved {
                theme::faint()
            } else {
                theme::dim()
            },
        ),
        Span::styled(fit(&first_line(p), room), text),
        Span::styled(
            format!("  {when}"),
            if p.previous_build && !resolved {
                theme::fg(theme::WARN)
            } else {
                theme::faint()
            },
        ),
    ]);
    if selected {
        line.style(Style::default().bg(theme::SELECTED_BG))
    } else {
        line
    }
}

/// What a problem is with: its service or frontend, the resource it names,
/// or the app.
fn subject(p: &crate::event::Problem) -> &str {
    match (p.unit.as_str(), p.resource.as_str()) {
        ("", "") => "app",
        ("", resource) => resource,
        (unit, _) => unit,
    }
}

/// The line that says the most about a problem: its summary, and for a unit
/// that died, the last thing it wrote — which is usually the error itself.
fn first_line(p: &crate::event::Problem) -> String {
    let last = p.detail.lines().rev().find(|l| !l.trim().is_empty());
    match (p.kind, last) {
        (ProblemKind::Parse | ProblemKind::Config, _) | (_, None) => p.summary.clone(),
        (_, Some(last)) => format!("{} · {}", p.summary, last.trim()),
    }
}

/// The selected problem, explained, in `room` lines.
fn detail(model: &Model, item: &ProblemItem, expanded: bool, room: usize) -> Vec<Line<'static>> {
    let p = &item.problem;
    let unit = subject(p);
    let what = match p.kind {
        ProblemKind::Parse => "failed to parse",
        ProblemKind::Build => "failed to build",
        ProblemKind::Startup => "failed to start",
        ProblemKind::Crash => "exited",
        ProblemKind::Migration => "failed to migrate",
        ProblemKind::Config => "has invalid config",
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(format!("  {unit}"), theme::bold(theme::WHITE)),
        Span::styled(format!(" · {what}"), theme::bold(theme::CRIT)),
    ])];

    let mut facts = Vec::new();
    if let Some(code) = p.exit_code {
        facts.push(format!("exit code {code}"));
    }
    if !p.command.is_empty() {
        facts.push(p.command.clone());
    }
    if p.attempts > 1 {
        facts.push(format!("failed {} times", p.attempts));
    }
    if p.previous_build {
        facts.push(match p.kind {
            ProblemKind::Config => "running services keep their last valid values".to_string(),
            _ => "serving previous build".to_string(),
        });
    }
    if let Some(at) = item.resolved_ms {
        facts.push(format!("resolved {}", model.time.hms(at)));
    }
    if !facts.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("  {}", facts.join(" · ")),
            theme::dim(),
        )));
    }
    lines.push(Line::default());

    let evidence: Vec<&str> = p.detail.lines().collect();
    if evidence.is_empty() {
        lines.push(Line::from(Span::styled("  (no output)", theme::faint())));
        return lines;
    }
    // A rendered diagnostic is read top-down; a dead unit's output from the end.
    let from_the_top = p.kind == ProblemKind::Parse;
    let budget = if expanded {
        room.saturating_sub(lines.len() + 2).max(TAIL)
    } else {
        TAIL
    };
    let shown: Vec<&str> = if from_the_top {
        evidence.iter().take(budget).copied().collect()
    } else {
        evidence[evidence.len().saturating_sub(budget)..].to_vec()
    };
    let hidden = evidence.len() - shown.len();
    let title = if from_the_top {
        "DIAGNOSTICS"
    } else {
        "OUTPUT"
    };
    let mut header = vec![Span::styled(
        format!("  {title}"),
        theme::bold(theme::ACCENT),
    )];
    if hidden > 0 {
        let which = if from_the_top { "more" } else { "earlier" };
        header.push(Span::styled(
            format!("  last {} lines · ⋯ {hidden} {which}  ", shown.len()),
            theme::faint(),
        ));
        header.push(Span::styled("x", theme::bold(theme::INK)));
        header.push(Span::styled(" expand", theme::faint()));
    }
    lines.push(Line::from(header));
    let last = shown.len() - 1;
    for (i, text) in shown.iter().enumerate() {
        // The last line a dead unit wrote is usually the error itself.
        let style = if !from_the_top && i == last {
            theme::bold(theme::CRIT)
        } else if from_the_top {
            theme::ink()
        } else {
            theme::dim()
        };
        lines.push(Line::from(vec![
            Span::styled("  │ ", theme::line()),
            Span::styled(truncate(text, 400), style),
        ]));
    }
    lines
}

#[cfg(test)]
mod tests {
    use crate::app::Model;
    use crate::app::tests::*;
    use crate::event::*;
    use crate::view::tests::rows;
    use encore_run_model::TimeFmt;

    fn view(model: &mut Model, height: u16) -> Vec<String> {
        rows(model, 100, height + 2)[..usize::from(height)].to_vec()
    }

    #[test]
    fn with_nothing_wrong_it_says_so() {
        let mut m = Model::new(TimeFmt::utc());
        m.on_key(key('e'));
        assert_eq!(view(&mut m, 3), ["ERRORS  no errors", "", "  No errors."]);
    }

    #[test]
    fn the_selected_problem_is_explained_with_its_evidence() {
        let mut m = Model::new(TimeFmt::utc());
        let mut failed = problem("startup/reports", "reports");
        if let RunEvent::Problem(p) = &mut failed {
            p.attempts = 3;
        }
        m.apply(at(0, failed));
        m.on_key(key('e'));
        assert_eq!(
            view(&mut m, 11),
            [
                "ERRORS  1 open",
                "",
                "▌ ✗ reports   startup  failed to start · exit code 1 · ModuleNotFoundError: …  12:04:31 · 3 attempts",
                "────────────────────────────────────────────────────────────────────────────────────────────────────",
                "  reports · failed to start",
                "  exit code 1 · uv run python -m reports · failed 3 times",
                "",
                "  OUTPUT",
                "  │ Traceback (most recent call last):",
                "  │   File \"reports/main.py\", line 3, in <module>",
                "  │ ModuleNotFoundError: No module named 'openpyxl'",
            ]
        );
    }

    #[test]
    fn resolved_problems_are_kept_to_look_back_on() {
        let mut m = Model::new(TimeFmt::utc());
        m.apply(at(0, problem("build/billing", "billing")));
        m.apply(at(
            11_000,
            RunEvent::ProblemResolved("build/billing".into()),
        ));
        m.on_key(key('e'));
        let rows = view(&mut m, 4);
        assert_eq!(rows[0], "ERRORS  no errors · 1 resolved this run");
        assert_eq!(
            rows[2],
            "  No open errors. Press a to show resolved errors."
        );

        m.on_key(key('a'));
        let rows = view(&mut m, 4);
        assert!(rows[2].starts_with("▌ ✓ billing   startup"), "{}", rows[2]);
        assert!(rows[2].ends_with("12:04:31 → 12:04:42"), "{}", rows[2]);
    }

    #[test]
    fn long_output_shows_its_tail_until_expanded() {
        let mut m = Model::new(TimeFmt::utc());
        let mut noisy = problem("build/billing", "billing");
        if let RunEvent::Problem(p) = &mut noisy {
            p.detail = (1..=40)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n");
        }
        m.apply(at(0, noisy));
        m.on_key(key('e'));
        let rows = view(&mut m, 40);
        assert_eq!(rows[7], "  OUTPUT  last 12 lines · ⋯ 28 earlier  x expand");
        assert_eq!(rows[8], "  │ line 29");
        assert_eq!(rows[19], "  │ line 40");

        m.on_key(key('x'));
        let rows = view(&mut m, 40);
        assert!(rows.iter().any(|r| r == "  │ line 12"), "{rows:#?}");
    }
}
