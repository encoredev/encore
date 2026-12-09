//! The Policies view: what the app's policies found, as the latest report
//! said.
//!
//! Policies never fail the run: a finding is a warning, though one that would
//! stop a deploy is marked blocking. The findings are listed, and the
//! selected one is shown underneath as the daemon rendered it, with its
//! source.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{fit, rule, truncate};
use crate::app::{Model, View};
use crate::event::{PolicyFinding, PolicyFindingKind};
use crate::theme;

/// How many of a finding's lines are shown before it is expanded.
const HEAD: usize = 12;

pub(super) fn render(frame: &mut Frame, model: &Model, area: Rect) {
    let View::Policies(view) = &model.view else {
        return;
    };
    let width = area.width as usize;
    let report = &model.policy;
    let findings = &report.findings;

    let mut summary = match findings.len() {
        0 => "all policies passing".to_string(),
        1 => "1 finding".to_string(),
        n => format!("{n} findings"),
    };
    match report.blocking() {
        0 => {}
        n => summary.push_str(&format!(" · {n} blocking")),
    }
    let policies = match report.policies {
        1 => "1 policy".to_string(),
        n => format!("{n} policies"),
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled("POLICIES", theme::bold(theme::WARN)),
            Span::styled(format!("  {summary} · {policies}"), theme::faint()),
        ]),
        Line::default(),
    ];

    if findings.is_empty() {
        lines.push(Line::from(Span::styled(
            "  No policy violations.",
            theme::dim(),
        )));
        frame.render_widget(Paragraph::new(lines), area);
        return;
    }

    let selected = view.selected.min(findings.len() - 1);
    for (i, finding) in findings.iter().enumerate() {
        lines.push(list_row(finding, i == selected, width));
    }
    lines.push(rule(width));
    lines.extend(detail(&findings[selected], view.expanded, {
        let used = lines.len().min(area.height as usize);
        area.height as usize - used
    }));
    frame.render_widget(Paragraph::new(lines), area);
}

/// What a finding is about: its policy, or for one that can't be read, that.
fn policy_label(f: &PolicyFinding) -> &str {
    match f.policy.as_str() {
        "" => "unreadable",
        policy => policy,
    }
}

/// One finding in the list: its policy, its subject and its message.
fn list_row(f: &PolicyFinding, selected: bool, width: usize) -> Line<'static> {
    let subject = match f.subject.as_str() {
        "" => f.file.as_str(),
        subject => subject,
    };
    let fixed = 2 + 2 + 18 + 36;
    let room = width.saturating_sub(fixed).max(10);
    let line = Line::from(vec![
        Span::styled(if selected { "▌ " } else { "  " }, theme::accent()),
        Span::styled("▲ ", theme::fg(theme::WARN)),
        Span::styled(
            fit(policy_label(f), 18),
            if selected {
                theme::bold(theme::WHITE)
            } else {
                theme::bold(theme::INK)
            },
        ),
        Span::styled(format!("{} ", fit(subject, 35)), theme::dim()),
        Span::styled(fit(&f.message, room), theme::ink()),
    ]);
    if selected {
        line.style(Style::default().bg(theme::SELECTED_BG))
    } else {
        line
    }
}

/// The selected finding, as the daemon rendered it, in `room` lines.
fn detail(f: &PolicyFinding, expanded: bool, room: usize) -> Vec<Line<'static>> {
    let what = match (f.kind, f.blocking) {
        (PolicyFindingKind::Invalid, _) => "invalid · blocks deploy",
        (PolicyFindingKind::Violation, true) => "violation · blocks deploy",
        (PolicyFindingKind::Violation, false) => "violation · warning",
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(format!("  {}", policy_label(f)), theme::bold(theme::WHITE)),
        Span::styled(format!(" · {what}"), theme::bold(theme::WARN)),
    ])];
    let mut facts = Vec::new();
    if !f.subject.is_empty() {
        facts.push(f.subject.clone());
    }
    if !f.domain.is_empty() {
        facts.push(format!("domain {}", f.domain));
    }
    if !f.file.is_empty() {
        facts.push(match f.line {
            0 => f.file.clone(),
            line => format!("{}:{line}", f.file),
        });
    }
    if !facts.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("  {}", facts.join(" · ")),
            theme::dim(),
        )));
    }
    lines.push(Line::default());

    let text = if f.rendered.is_empty() {
        f.message.as_str()
    } else {
        f.rendered.as_str()
    };
    let evidence: Vec<&str> = text.lines().collect();
    let budget = if expanded {
        room.saturating_sub(lines.len() + 2).max(HEAD)
    } else {
        HEAD
    };
    let shown: Vec<&str> = evidence.iter().take(budget).copied().collect();
    let hidden = evidence.len() - shown.len();
    let mut header = vec![Span::styled("  FINDING", theme::bold(theme::ACCENT))];
    if hidden > 0 {
        header.push(Span::styled(
            format!("  first {} lines · ⋯ {hidden} more  ", shown.len()),
            theme::faint(),
        ));
        header.push(Span::styled("x", theme::bold(theme::INK)));
        header.push(Span::styled(" expand", theme::faint()));
    }
    lines.push(Line::from(header));
    for text in shown {
        lines.push(Line::from(vec![
            Span::styled("  │ ", theme::line()),
            Span::styled(truncate(text, 400), theme::ink()),
        ]));
    }
    lines
}

#[cfg(test)]
mod tests {
    use crate::app::Model;
    use crate::app::tests::*;
    use crate::view::tests::rows;
    use encore_run_model::TimeFmt;

    #[test]
    fn a_banner_counts_the_findings_above_every_view() {
        let mut m = Model::new(TimeFmt::utc());
        m.apply(at(0, policy_report()));
        let rows = rows(&mut m, 100, 10);
        assert_eq!(
            rows[0],
            " ▲ 2 policy findings, 1 blocking  pci-writes on resource_link:reports->postgres_database:…  view  p"
        );
        assert_eq!(m.layout.policy_banner, Some(0));
        // In the feed, the key that opens them is offered.
        assert!(rows[9].contains("p policies"), "{}", rows[9]);
    }

    #[test]
    fn the_view_lists_the_findings_and_shows_the_selected_one() {
        let mut m = Model::new(TimeFmt::utc());
        m.apply(at(0, policy_report()));
        m.on_key(key('p'));
        let rows = rows(&mut m, 100, 14);
        assert_eq!(
            &rows[1..11],
            [
                "POLICIES  2 findings · 1 blocking · 2 policies",
                "",
                "▌ ▲ pci-writes        resource_link:reports->postgres_da… reports writes PCI data",
                "  ▲ kept-inside       resource_link:reports->postgres_da… reports writes PCI data",
                "────────────────────────────────────────────────────────────────────────────────────────────────────",
                "  pci-writes · violation · blocks deploy",
                "  resource_link:reports->postgres_database:ledger · reports/api.ts:6",
                "",
                "  FINDING",
                "  │ error[ENC0061]: policy violation in `pci-writes`: reports writes PCI data",
            ]
        );
        assert_eq!(rows[11], "  │  --> reports/api.ts:6:9");
        assert!(rows[13].starts_with(" esc feed"), "{}", rows[13]);
    }
}
