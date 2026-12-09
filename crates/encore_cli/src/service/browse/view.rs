//! Draws the picker. Two layouts: on a terminal of at least
//! [`WIDE_COLS`]×[`WIDE_ROWS`], the list and the highlighted template's
//! preview side by side; on a smaller one the list alone, with a three-line
//! summary of the highlighted template under it, and the preview, the file
//! reader and the name form each a screen of their own.
//!
//! Everything is on a grid of single-width cells, one font size: emphasis
//! comes from weight and colour only, as in the `encore run` TUI, whose
//! palette this shares ([`theme`]).

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Widget};

use encore_parser::service::identifier;
use encore_platform::service_templates::ServiceTemplate;

use super::preview::{Preview, PreviewFile};
use super::state::{Field, FilesView, LANGS, Loading, Mode, NameForm, State, Tab};
use crate::service::catalog::Category;
use crate::service::setup::Added;

/// The smallest terminal the side-by-side layout is used on.
pub const WIDE_COLS: u16 = 120;
pub const WIDE_ROWS: u16 = 30;
/// Below this many rows the compact list drops its summary strip.
const STRIP_ROWS: u16 = 20;
/// The smallest terminal the picker runs on at all; on a smaller one the
/// templates are listed as text instead.
pub const MIN_COLS: u16 = 60;
pub const MIN_ROWS: u16 = 12;

/// The palette of the `encore run` TUI: Encore violet as the single accent,
/// the other colours only for meaning.
/// The palette, written for a dark background. On a light one (`detect`),
/// each drawn frame is translated to its light counterpart (`adapt`).
pub(super) mod theme {
    use std::sync::atomic::{AtomicBool, Ordering};

    use ratatui::buffer::Buffer;
    use ratatui::style::Color;

    pub const ACCENT: Color = Color::Rgb(0xB4, 0x9D, 0xFF);
    /// Text on the accent.
    pub const ON_ACCENT: Color = Color::Rgb(0x14, 0x13, 0x1B);
    pub const WHITE: Color = Color::Rgb(0xFF, 0xFF, 0xFF);
    pub const INK: Color = Color::Rgb(0xD6, 0xD6, 0xE4);
    pub const DIM: Color = Color::Rgb(0x8A, 0x88, 0x9C);
    pub const FAINT: Color = Color::Rgb(0x5A, 0x59, 0x70);
    pub const GOOD: Color = Color::Rgb(0x5F, 0xD9, 0x8A);
    pub const WARN: Color = Color::Rgb(0xF3, 0xC2, 0x4B);
    pub const CRIT: Color = Color::Rgb(0xFF, 0x7D, 0x7D);
    pub const INFO: Color = Color::Rgb(0x5F, 0xE3, 0xD0);
    /// Rules and tree lines.
    pub const LINE: Color = Color::Rgb(0x3E, 0x3D, 0x50);
    /// The search line's and key bar's background.
    pub const BAR_BG: Color = Color::Rgb(0x1C, 0x1B, 0x25);
    /// The highlighted row's background.
    pub const SELECTED_BG: Color = Color::Rgb(0x23, 0x22, 0x2E);
    /// A chosen value's background, and the service's name filled in.
    pub const CHIP_BG: Color = Color::Rgb(0x2B, 0x29, 0x40);
    /// An overlay's background.
    pub const PANEL_BG: Color = Color::Rgb(0x1B, 0x1A, 0x23);

    /// Whether the terminal's background is light, as [`detect`] found it.
    static LIGHT: AtomicBool = AtomicBool::new(false);

    /// Asks the terminal whether its background is light, for [`adapt`].
    /// Called once before the picker reads input: the terminal answers on
    /// stdin. A terminal that doesn't answer is taken to be dark.
    pub fn detect() {
        let light = matches!(
            terminal_colorsaurus::theme_mode(terminal_colorsaurus::QueryOptions::default()),
            Ok(terminal_colorsaurus::ThemeMode::Light)
        );
        LIGHT.store(light, Ordering::Relaxed);
    }

    /// Translates a drawn frame to the light palette when the terminal is
    /// light.
    pub fn adapt(buf: &mut Buffer) {
        if !LIGHT.load(Ordering::Relaxed) {
            return;
        }
        for cell in &mut buf.content {
            cell.fg = light(cell.fg);
            cell.bg = light(cell.bg);
        }
    }

    /// A palette color's counterpart on a light background: darker for text
    /// and marks, so they keep their contrast; pale for backgrounds and rules,
    /// so they stay in the background. The same values as `encore run`'s.
    fn light(color: Color) -> Color {
        match color {
            ACCENT => Color::Rgb(0x69, 0x41, 0xE0),
            ON_ACCENT => Color::Rgb(0xFF, 0xFF, 0xFF),
            WHITE => Color::Rgb(0x15, 0x14, 0x1C),
            INK => Color::Rgb(0x2E, 0x2C, 0x3B),
            DIM => Color::Rgb(0x5E, 0x5B, 0x70),
            FAINT => Color::Rgb(0x8E, 0x8B, 0xA0),
            GOOD => Color::Rgb(0x16, 0x79, 0x4A),
            WARN => Color::Rgb(0x8F, 0x5F, 0x00),
            CRIT => Color::Rgb(0xC4, 0x30, 0x2B),
            INFO => Color::Rgb(0x0B, 0x74, 0x68),
            LINE => Color::Rgb(0xC8, 0xC5, 0xD6),
            BAR_BG => Color::Rgb(0xF2, 0xF1, 0xF7),
            SELECTED_BG => Color::Rgb(0xEF, 0xEE, 0xF5),
            CHIP_BG => Color::Rgb(0xE7, 0xE3, 0xFA),
            PANEL_BG => Color::Rgb(0xF7, 0xF6, 0xFB),
            other => other,
        }
    }

    /// Every palette color has a light counterpart, or it would draw its
    /// dark self on a light terminal.
    #[test]
    fn every_color_has_a_light_counterpart() {
        let palette = [
            ACCENT,
            ON_ACCENT,
            WHITE,
            INK,
            DIM,
            FAINT,
            GOOD,
            WARN,
            CRIT,
            INFO,
            LINE,
            BAR_BG,
            SELECTED_BG,
            CHIP_BG,
            PANEL_BG,
        ];
        for color in palette {
            assert_ne!(light(color), color, "{color:?} has no light counterpart");
        }
        assert_eq!(light(Color::Reset), Color::Reset);
    }
}

use theme::*;

fn fg(color: Color) -> Style {
    Style::new().fg(color)
}

fn bold(color: Color) -> Style {
    fg(color).add_modifier(Modifier::BOLD)
}

/// Whether a terminal of `area` gets the compact layout.
pub fn is_compact(area: Rect) -> bool {
    area.width < WIDE_COLS || area.height < WIDE_ROWS
}

/// Draws the picker. `tick` drives the spinner of whatever is loading.
pub fn render(state: &mut State, frame: &mut Frame, tick: usize) {
    let area = frame.area();
    state.compact = is_compact(area);
    if !state.compact && matches!(state.mode, Mode::Details) {
        state.mode = Mode::Browse;
    }
    let buf = frame.buffer_mut();
    let compact = state.compact;
    match &state.mode {
        Mode::Details => details_screen(state, buf, area, tick),
        Mode::Files(view) => {
            let view = *view;
            files_screen(state, buf, area, view);
        }
        Mode::Name(_) if compact => name_screen(state, buf, area),
        Mode::Name(_) => {
            browse_screen(state, buf, area, tick);
            dim(buf, area);
            name_dialog(state, buf, area);
            // The keys are the dialog's, so they stay lit.
            key_bar(state, buf, row(area, area.height - 1));
        }
        Mode::Language { cursor } => {
            let cursor = *cursor;
            browse_screen(state, buf, area, tick);
            language_menu(state, buf, area, cursor);
        }
        Mode::Help => {
            browse_screen(state, buf, area, tick);
            help(buf, area);
        }
        Mode::Browse | Mode::Typing => browse_screen(state, buf, area, tick),
    }
}

// --- the list ---------------------------------------------------------------

fn browse_screen(state: &State, buf: &mut Buffer, area: Rect, tick: usize) {
    let w = area.width;
    tabs_line(state, buf, row(area, 0));
    query_bar(state, buf, row(area, 1), tick);
    let keys = row(area, area.height - 1);
    key_bar(state, buf, keys);

    if state.compact {
        let strip = area.height >= STRIP_ROWS;
        // The list, then a rule, the summary, a blank line and the keys.
        let below = if strip { 6 } else { 1 };
        let list = Rect::new(area.x, area.y + 3, w, area.height.saturating_sub(3 + below));
        template_list(state, buf, list, false, tick);
        if strip {
            let rule_y = area.y + area.height - 6;
            let shown = state.visible(state.tab).len();
            let note = if shown == 0 {
                String::new()
            } else {
                format!(" {} of {shown} ", state.index() + 1)
            };
            rule(buf, row(area, rule_y - area.y), &note);
            summary_strip(state, buf, Rect::new(area.x, rule_y + 1, w, 3));
        }
        return;
    }

    let body = Rect::new(area.x, area.y + 3, w, area.height.saturating_sub(5));
    let list_w = (w * 48 / 100).min(84);
    let list = Rect::new(body.x, body.y, list_w, body.height);
    template_list(state, buf, list, true, tick);
    for y in body.y..body.y + body.height {
        buf.set_string(body.x + list_w + 1, y, "│", fg(LINE));
    }
    let px = body.x + list_w + 3;
    let preview = Rect::new(px, body.y, w.saturating_sub(px - area.x + 1), body.height);
    preview_pane(state, buf, preview, tick);
}

/// One row of `area`.
fn row(area: Rect, y: u16) -> Rect {
    Rect::new(area.x, area.y + y, area.width, 1)
}

fn put(buf: &mut Buffer, area: Rect, spans: Vec<Span<'_>>) -> u16 {
    buf.set_line(area.x, area.y, &Line::from(spans), area.width)
        .0
        - area.x
}

/// Writes `spans` ending at `area`'s right edge.
fn put_right(buf: &mut Buffer, area: Rect, spans: Vec<Span<'_>>) {
    let width: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let width = (width as u16).min(area.width);
    let at = Rect::new(area.x + area.width - width, area.y, width, 1);
    put(buf, at, spans);
}

/// `text` cut to `width` characters, ending in `…` when it was cut.
fn fit(text: &str, width: usize) -> String {
    if text.chars().count() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(width - 1).collect();
    out.push('…');
    out
}

/// `text` cut or padded to exactly `width` characters.
fn pad(text: &str, width: usize) -> String {
    format!("{:width$}", fit(text, width))
}

/// `text` word-wrapped at `width`.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            lines.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&fit(word, width));
    }
    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

/// A horizontal rule across `area`, with `note` near its right end.
fn rule(buf: &mut Buffer, area: Rect, note: &str) {
    let w = area.width as usize;
    let note_w = note.chars().count();
    let left = w.saturating_sub(note_w + 2);
    put(
        buf,
        area,
        vec![
            Span::styled("─".repeat(left), fg(LINE)),
            Span::styled(note.to_owned(), fg(FAINT)),
            Span::styled("──", fg(LINE)),
        ],
    );
}

/// What a category is called in the picker.
fn category_title(c: Category) -> &'static str {
    match c {
        Category::Integration => "Integrations",
        Category::Framework => "Frameworks",
        Category::Demo => "Examples",
    }
}

/// What a category holds, in a few words.
fn category_blurb(c: Category) -> &'static str {
    match c {
        Category::Integration => "third-party services",
        Category::Framework => "web frameworks as Encore services",
        Category::Demo => "Encore building blocks in action",
    }
}

fn tabs_line(state: &State, buf: &mut Buffer, area: Rect) {
    let mut spans = Vec::new();
    for (i, tab) in state.tabs().into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        let (title, count) = match tab {
            Tab::Matches => (
                "Matches",
                match &state.search {
                    Some(s) if matches!(s.results, Loading::Pending) => "…".to_owned(),
                    _ => state.visible(tab).len().to_string(),
                },
            ),
            Tab::Category(c) => (category_title(c), state.visible(tab).len().to_string()),
        };
        if tab == state.tab {
            spans.push(Span::styled(
                format!(" {title} {count} "),
                bold(ON_ACCENT).bg(ACCENT),
            ));
        } else if count == "0" {
            spans.push(Span::styled(format!(" {title} {count} "), fg(FAINT)));
        } else {
            spans.push(Span::styled(format!(" {title}"), fg(INK)));
            spans.push(Span::styled(format!(" {count} "), fg(FAINT)));
        }
    }
    let used = put(buf, area, spans);

    let total = format!("{} templates ", state.total());
    let right = match state.tab {
        Tab::Category(c) if !state.compact => format!("{} · {total}", category_blurb(c)),
        _ => total,
    };
    if (used as usize) + right.chars().count() + 2 <= area.width as usize {
        put_right(buf, area, vec![Span::styled(right, fg(FAINT))]);
    }
}

fn query_bar(state: &State, buf: &mut Buffer, area: Rect, tick: usize) {
    buf.set_style(area, Style::new().bg(BAR_BG));
    let typing = matches!(state.mode, Mode::Typing);
    let mut spans = vec![Span::styled(" / ", bold(ACCENT))];
    if state.query.is_empty() && !typing {
        spans.push(Span::styled("search", fg(FAINT)));
    } else {
        spans.push(Span::styled(state.query.clone(), fg(WHITE)));
        if typing {
            spans.push(Span::styled("▏", fg(ACCENT)));
        }
    }
    put(buf, area, spans);

    let lang = state.lang.as_deref().unwrap_or("any");
    let chosen = if state.lang.is_some() {
        fg(ACCENT).bg(CHIP_BG).add_modifier(Modifier::BOLD)
    } else {
        bold(INK)
    };
    let mut right = Vec::new();
    match state.search.as_ref().map(|s| &s.results) {
        Some(Loading::Pending) => right.push(Span::styled(
            format!("{} matching on encore.dev   ", spinner(tick)),
            fg(DIM),
        )),
        Some(Loading::Failed(_)) => {
            right.push(Span::styled("search failed   ", fg(CRIT)));
        }
        _ if typing && !state.query.is_empty() => {
            right.push(Span::styled("⏎ match by description   ", fg(FAINT)))
        }
        _ => {}
    }
    if state.compact {
        right.push(Span::styled("l", bold(INK)));
        right.push(Span::styled(" lang: ", fg(DIM)));
        right.push(Span::styled(format!("{lang} "), chosen));
    } else {
        right.push(Span::styled("lang ", fg(DIM)));
        right.push(Span::styled(format!(" {lang} ▾ "), chosen));
    }
    put_right(buf, area, right);
}

/// The braille spinner the CLI's [`Spinner`](crate::term::Spinner) uses.
fn spinner(tick: usize) -> &'static str {
    const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    FRAMES[tick % FRAMES.len()]
}

/// The kinds of infrastructure a template's tags say it uses, for the list's
/// "uses" column.
fn uses(t: &ServiceTemplate) -> String {
    const KINDS: [(&str, &str); 6] = [
        ("postgres", "postgres"),
        ("pubsub", "pub/sub"),
        ("cron", "cron"),
        ("objects", "objects"),
        ("redis", "redis"),
        ("secrets", "secrets"),
    ];
    KINDS
        .iter()
        .filter(|(tag, _)| t.tags.iter().any(|t| t == tag))
        .map(|(_, shown)| *shown)
        .collect::<Vec<_>>()
        .join(" · ")
}

fn short_lang(lang: &str) -> &str {
    match lang {
        "typescript" => "ts",
        "python" => "py",
        "rust" => "rs",
        other => other,
    }
}

fn template_list(state: &State, buf: &mut Buffer, area: Rect, header: bool, tick: usize) {
    if area.height == 0 {
        return;
    }
    let shown = state.visible(state.tab);
    let w = area.width as usize;
    let title_w = w.saturating_sub(2 + 6 + 18).clamp(14, 36);
    let mut y = area.y;
    if header && !shown.is_empty() {
        put(
            buf,
            Rect::new(area.x, y, area.width, 1),
            vec![Span::styled(
                format!("  {}{}uses", pad("template", title_w), pad("lang", 6)),
                fg(FAINT),
            )],
        );
        y += 1;
    }

    if shown.is_empty() {
        let message = empty_message(state, tick);
        put(
            buf,
            Rect::new(area.x, y, area.width, 1),
            vec![Span::styled(format!("  {message}"), fg(DIM))],
        );
        return;
    }

    let rows = (area.y + area.height).saturating_sub(y) as usize;
    let at = state.index();
    let offset = at.saturating_sub(rows.saturating_sub(1));
    for (i, t) in shown.iter().enumerate().skip(offset).take(rows) {
        let line = Rect::new(area.x, y, area.width, 1);
        let selected = i == at;
        if selected {
            buf.set_style(line, Style::new().bg(SELECTED_BG));
        }
        put(
            buf,
            line,
            vec![
                Span::styled(if selected { "▌ " } else { "  " }, fg(ACCENT)),
                Span::styled(
                    pad(&t.title, title_w),
                    if selected { bold(WHITE) } else { fg(INK) },
                ),
                Span::styled(pad(short_lang(&t.lang), 6), fg(DIM)),
                Span::styled(
                    fit(&uses(t), w.saturating_sub(2 + title_w + 6)),
                    fg(if selected { DIM } else { FAINT }),
                ),
            ],
        );
        y += 1;
    }
}

/// What an empty tab says.
fn empty_message(state: &State, tick: usize) -> String {
    match state.tab {
        Tab::Matches => match state.search.as_ref().map(|s| &s.results) {
            Some(Loading::Failed(err)) => format!("Search failed: {err}"),
            Some(Loading::Pending) | None => {
                format!("{} Matching your description on encore.dev…", spinner(tick))
            }
            Some(Loading::Ready(_)) if state.lang.is_some() => format!(
                "No {} templates match. Press x to show all languages.",
                state.lang.as_deref().unwrap_or_default()
            ),
            Some(Loading::Ready(_)) => "No templates match. Press esc to browse all.".to_owned(),
        },
        Tab::Category(c) => {
            let what = category_title(c).to_lowercase();
            if state.search.is_some() || !state.query.is_empty() {
                format!("No {what} match.")
            } else if let Some(lang) = &state.lang {
                format!("No {what} in {lang} yet · press / to describe what you need")
            } else {
                format!("No {what} yet.")
            }
        }
    }
}

// --- the preview ------------------------------------------------------------

/// Lines of text with their styles, laid out top to bottom.
type Lines<'a> = Vec<Line<'a>>;

fn draw_lines(buf: &mut Buffer, area: Rect, lines: &[Line<'_>]) {
    for (i, line) in lines.iter().take(area.height as usize).enumerate() {
        buf.set_line(area.x, area.y + i as u16, line, area.width);
    }
}

fn preview_pane(state: &State, buf: &mut Buffer, area: Rect, tick: usize) {
    let Some(t) = state.current() else {
        return;
    };
    let w = area.width as usize;
    let mut lines: Lines = Vec::new();

    let mut title = Line::from(Span::styled(t.title.clone(), bold(WHITE)));
    let id_room = w.saturating_sub(t.title.chars().count() + 2);
    if id_room > t.id.chars().count() {
        title
            .spans
            .push(Span::raw(" ".repeat(id_room - t.id.chars().count() + 2)));
        title.spans.push(Span::styled(t.id.clone(), fg(FAINT)));
    }
    lines.push(title);
    lines.push(Line::styled(facts(t), fg(DIM)));
    lines.push(Line::default());
    for l in wrap(&t.description, w.min(76)) {
        lines.push(Line::styled(l, fg(INK)));
    }
    lines.push(Line::default());

    match state.previews.get(&t.id) {
        None | Some(Loading::Pending) => lines.push(Line::styled(
            format!("{} Loading template…", spinner(tick)),
            fg(FAINT),
        )),
        Some(Loading::Failed(err)) => {
            for l in wrap(&format!("Could not load template: {err}"), w) {
                lines.push(Line::styled(l, fg(CRIT)));
            }
        }
        Some(Loading::Ready(p)) => {
            adds_lines(state, p, &p.name, &mut lines, w, true);
            lines.push(Line::default());
            files_lines(p, &mut lines, w);
        }
    }
    draw_lines(buf, area, &lines);
}

/// "integration · typescript · bun".
fn facts(t: &ServiceTemplate) -> String {
    let kind = match Category::of(t) {
        Category::Integration => "integration",
        Category::Framework => "framework",
        Category::Demo => "example",
    };
    let mut facts = vec![kind.to_owned(), t.lang.clone()];
    if !t.framework.is_empty() {
        facts.push(t.framework.clone());
    }
    facts.join(" · ")
}

/// The service's name as `to` rather than `from`, in what a template adds.
fn renamed(text: &str, from: &str, to: &str) -> String {
    if from.is_empty() || from == to {
        return text.to_owned();
    }
    // One pass, so a replacement is never matched again: with a name
    // without hyphens both forms are the same, and `to` contains `from`.
    let (ident_from, ident_to) = (identifier(from), identifier(to));
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(ident_from.as_str()) {
            out.push_str(&ident_to);
            rest = after;
        } else if let Some(after) = rest.strip_prefix(from) {
            out.push_str(to);
            rest = after;
        } else {
            let c = rest.chars().next().unwrap();
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// What the template adds, as the preview and the name form list it: the
/// service named `name`.
fn adds_lines(
    state: &State,
    p: &Preview,
    name: &str,
    lines: &mut Lines<'_>,
    w: usize,
    heading_note: bool,
) -> (usize, usize) {
    let mut heading = vec![Span::styled("ADDS", bold(ACCENT))];
    if heading_note {
        heading.push(Span::styled("  as service ", fg(FAINT)));
        heading.push(Span::styled(name.to_owned(), fg(INK)));
        heading.push(Span::styled(" · customizable when added", fg(FAINT)));
    }
    lines.push(Line::from(heading));
    let added: &Added = match &p.adds {
        Ok(added) => added,
        Err(err) => {
            for l in wrap(
                &format!("Could not preview resources: {err}"),
                w.saturating_sub(2),
            ) {
                lines.push(Line::styled(format!("  {l}"), fg(FAINT)));
            }
            return (20, 22);
        }
    };
    // Columns as wide as what is in them, as `setup::render` lays them out.
    let kind_w = added
        .resources
        .iter()
        .map(|r| r.kind.chars().count())
        .chain(added.secrets.iter().map(|_| "Secret".len()))
        .chain(std::iter::once("Files".len()))
        .max()
        .unwrap_or(0)
        + 3;
    let name_w = added
        .resources
        .iter()
        .map(|r| renamed(&r.name, &p.name, name).chars().count())
        .chain(added.secrets.iter().map(|s| s.name.chars().count()))
        .max()
        .unwrap_or(0)
        .max(16)
        .min(w.saturating_sub(kind_w + 14).max(12))
        + 3;
    let row = |kind: &str, what: String, detail: Span<'static>| {
        Line::from(vec![
            Span::styled(format!("  {}", pad(kind, kind_w)), fg(DIM)),
            Span::styled(pad(&what, name_w), fg(INK)),
            detail,
        ])
    };
    for r in &added.resources {
        let detail = r.detail.as_deref().map(|d| renamed(d, &p.name, name));
        lines.push(row(
            r.kind,
            renamed(&r.name, &p.name, name),
            Span::styled(detail.unwrap_or_default(), fg(FAINT)),
        ));
    }
    for s in &added.secrets {
        let set = state.secret_set(&s.name, s.service.as_deref());
        let (text, color) = match (set, heading_note) {
            (true, _) => ("set", GOOD),
            (false, true) => ("not set", WARN),
            (false, false) => ("set after adding", WARN),
        };
        lines.push(row("Secret", s.name.clone(), Span::styled(text, fg(color))));
    }
    (kind_w, name_w)
}

fn files_lines(p: &Preview, lines: &mut Lines<'_>, w: usize) {
    let mut heading = Line::from(vec![
        Span::styled("FILES ", bold(ACCENT)),
        Span::styled(
            format!("{} · {} lines", p.files.len(), p.line_count()),
            fg(FAINT),
        ),
    ]);
    let note = "→ view files";
    let used = heading.width();
    if used + note.len() + 2 < w {
        heading
            .spans
            .push(Span::raw(" ".repeat(w - used - note.chars().count())));
        heading.spans.push(Span::styled(note, fg(FAINT)));
    }
    lines.push(heading);
    lines.push(Line::styled(format!("  {}/", p.name), fg(DIM)));
    let name_w: usize = 40.min(w.saturating_sub(8));
    for r in &p.tree {
        let count = r
            .file
            .map(|i| p.files[i].lines.len().to_string())
            .unwrap_or_default();
        lines.push(Line::from(vec![
            Span::styled(format!("  {}", r.prefix), fg(FAINT)),
            Span::styled(
                pad(&r.name, name_w.saturating_sub(r.prefix.chars().count())),
                fg(INK),
            ),
            Span::styled(format!("{count:>5}"), fg(FAINT)),
        ]));
    }
}

/// The compact layout's summary of the highlighted template: its title, the
/// start of its description, and what it adds in a line.
fn summary_strip(state: &State, buf: &mut Buffer, area: Rect) {
    let Some(t) = state.current() else {
        return;
    };
    let w = area.width as usize;
    put(
        buf,
        row(area, 0),
        vec![
            Span::styled(format!("  {}", t.title), bold(WHITE)),
            Span::styled(format!("  {}", facts(t)), fg(DIM)),
        ],
    );
    put(
        buf,
        row(area, 1),
        vec![Span::styled(
            format!("  {}", fit(&t.description, w.saturating_sub(4))),
            fg(INK),
        )],
    );
    let mut adds = vec![Span::styled("  adds ", bold(ACCENT))];
    match state.previews.get(&t.id) {
        Some(Loading::Ready(p)) => match &p.adds {
            Ok(added) => {
                let mut parts: Vec<String> = Vec::new();
                for r in &added.resources {
                    let short = match r.kind {
                        "API" => "http",
                        "Postgres database" => "postgres",
                        "Pub/Sub topic" | "Pub/Sub subscription" => "pub/sub",
                        "Object storage bucket" => "objects",
                        "Cron job" => "cron",
                        "Redis database" => "redis",
                        other => other,
                    };
                    let short = short.to_lowercase();
                    if !parts.contains(&short) {
                        parts.push(short);
                    }
                }
                adds.push(Span::styled(parts.join(" · "), fg(INK)));
                let unset = added
                    .secrets
                    .iter()
                    .filter(|s| !state.secret_set(&s.name, s.service.as_deref()))
                    .count();
                if unset > 0 {
                    adds.push(Span::styled(" · ", fg(INK)));
                    adds.push(Span::styled(
                        format!("{unset} secret{} to set", if unset == 1 { "" } else { "s" }),
                        fg(WARN),
                    ));
                }
                adds.push(Span::styled(
                    format!(" · {} files", p.files.len()),
                    fg(FAINT),
                ));
            }
            Err(_) => adds.push(Span::styled(format!("{} files", p.files.len()), fg(FAINT))),
        },
        Some(Loading::Failed(_)) => adds.push(Span::styled("could not load template", fg(CRIT))),
        None | Some(Loading::Pending) => adds.push(Span::styled("…", fg(FAINT))),
    }
    put(buf, row(area, 2), adds);
}

// --- the details screen (compact) ------------------------------------------

/// A bar at the top of a screen of its own: where it is, and what's at its
/// right.
fn crumb_bar(buf: &mut Buffer, area: Rect, crumbs: &[&str], right: Vec<Span<'_>>) {
    buf.set_style(area, Style::new().bg(BAR_BG));
    let mut spans = vec![Span::styled(" ← ", fg(DIM))];
    for (i, crumb) in crumbs.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ›  ", fg(DIM)));
        }
        let last = i + 1 == crumbs.len();
        spans.push(Span::styled(
            crumb.to_string(),
            if last { bold(WHITE) } else { fg(DIM) },
        ));
    }
    put(buf, area, spans);
    put_right(buf, area, right);
}

fn details_screen(state: &State, buf: &mut Buffer, area: Rect, tick: usize) {
    let Some(t) = state.current() else {
        return;
    };
    let shown = state.visible(state.tab).len();
    crumb_bar(
        buf,
        row(area, 0),
        &["templates", &t.title],
        vec![Span::styled(
            format!("{} of {shown} ", state.index() + 1),
            fg(FAINT),
        )],
    );
    let w = area.width as usize;
    let mut lines: Lines = vec![Line::styled(format!("{} · {}", facts(t), t.id), fg(DIM))];
    for l in wrap(&t.description, w.saturating_sub(4).min(76)) {
        lines.push(Line::styled(l, fg(INK)));
    }
    lines.push(Line::default());
    match state.previews.get(&t.id) {
        None | Some(Loading::Pending) => lines.push(Line::styled(
            format!("{} Loading template…", spinner(tick)),
            fg(FAINT),
        )),
        Some(Loading::Failed(err)) => lines.push(Line::styled(
            fit(&format!("Could not load template: {err}"), w),
            fg(CRIT),
        )),
        Some(Loading::Ready(p)) => {
            adds_lines(state, p, &p.name, &mut lines, w, true);
            lines.push(Line::default());
            files_lines(p, &mut lines, w.saturating_sub(4));
        }
    }
    let body = Rect::new(
        area.x + 2,
        area.y + 2,
        area.width.saturating_sub(2),
        area.height.saturating_sub(4),
    );
    draw_lines(buf, body, &lines);
    key_bar(state, buf, row(area, area.height - 1));
}

// --- the file reader --------------------------------------------------------

fn files_screen(state: &mut State, buf: &mut Buffer, area: Rect, view: FilesView) {
    let compact = state.compact;
    let Some(t) = state.current() else {
        return;
    };
    let title = t.title.clone();
    let Some(Loading::Ready(p)) = state.previews.get(&t.id) else {
        return;
    };
    let Some(file) = p.files.get(view.file) else {
        return;
    };

    // Rows for code: below the bar (and a blank line and the file's heading
    // when wide), above the status line (compact), a blank line and the keys.
    let code_rows = if compact {
        area.height.saturating_sub(4)
    } else {
        area.height.saturating_sub(6)
    };

    if compact {
        crumb_bar(
            buf,
            row(area, 0),
            &[&title, &file.path],
            vec![Span::styled(
                format!(
                    "file {} of {} · {} lines ",
                    view.file + 1,
                    p.files.len(),
                    file.lines.len()
                ),
                fg(FAINT),
            )],
        );
        let code = Rect::new(area.x, area.y + 1, area.width, code_rows);
        code_lines(state, p, file, buf, code, view, false);
        status_line(
            state,
            p,
            file,
            buf,
            row(area, area.height - 3),
            view,
            code_rows,
        );
    } else {
        crumb_bar(
            buf,
            row(area, 0),
            &["templates", &title, "files"],
            vec![
                Span::styled("shown as service ", fg(FAINT)),
                Span::styled(p.name.clone(), fg(ACCENT)),
                Span::styled(" · placeholders filled ", fg(FAINT)),
            ],
        );
        let tree_w = 38u16.min(area.width / 3);
        let body_y = area.y + 2;
        file_tree(
            p,
            buf,
            Rect::new(area.x, body_y, tree_w, code_rows + 1),
            view.file,
        );
        for y in body_y..body_y + code_rows + 1 {
            buf.set_string(area.x + tree_w + 1, y, "│", fg(LINE));
        }
        let cx = area.x + tree_w + 3;
        let cw = area.width.saturating_sub(tree_w + 4);
        let last = (view.scroll + code_rows as usize).min(file.lines.len());
        let mut heading = vec![
            Span::styled(file.path.clone(), bold(WHITE)),
            Span::styled(
                format!(
                    "  {} lines · lines {}–{}",
                    file.lines.len(),
                    view.scroll + 1,
                    last
                ),
                fg(FAINT),
            ),
        ];
        if file.notes.is_empty() {
            heading.truncate(2);
        }
        put(buf, Rect::new(cx, body_y, cw, 1), heading);
        if !file.notes.is_empty() {
            put_right(
                buf,
                Rect::new(cx, body_y, cw, 1),
                vec![Span::styled("annotated resources ", fg(FAINT))],
            );
        }
        let code = Rect::new(cx, body_y + 1, cw, code_rows);
        code_lines(state, p, file, buf, code, view, true);
    }
    state.viewport = code_rows as usize;
    key_bar(state, buf, row(area, area.height - 1));
}

fn file_tree(p: &Preview, buf: &mut Buffer, area: Rect, current: usize) {
    let mut lines: Lines = vec![
        Line::from(vec![
            Span::styled("  FILES ", bold(ACCENT)),
            Span::styled(p.files.len().to_string(), fg(FAINT)),
        ]),
        Line::styled(format!("  {}/", p.name), fg(DIM)),
    ];
    let mut selected_row = None;
    for r in &p.tree {
        let here = r.file == Some(current);
        if here {
            selected_row = Some(lines.len());
        }
        lines.push(Line::from(vec![
            Span::styled(if here { "▌ " } else { "  " }, fg(ACCENT)),
            Span::styled(r.prefix.clone(), fg(FAINT)),
            Span::styled(
                r.name.clone(),
                if here {
                    bold(WHITE)
                } else if r.file.is_some() {
                    fg(INK)
                } else {
                    fg(DIM)
                },
            ),
        ]));
    }
    if let Some(at) = selected_row.filter(|&at| at < area.height as usize) {
        buf.set_style(row(area, at as u16), Style::new().bg(SELECTED_BG));
    }
    draw_lines(buf, area, &lines);
}

/// Whether a line of code is a comment, which is shown faint.
fn is_comment(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("//")
        || t.starts_with('#')
        || t.starts_with("--")
        || t.starts_with("/*")
        || t.starts_with("* ")
}

fn note_text(state: &State, note: &super::preview::Note) -> (String, Color) {
    if note.secret {
        if state.secret_set(&note.name, note.service.as_deref()) {
            ("secret · set".to_owned(), GOOD)
        } else {
            ("secret · not set".to_owned(), WARN)
        }
    } else {
        (format!("{} {}", note.kind, note.name), DIM)
    }
}

fn code_lines(
    state: &State,
    p: &Preview,
    file: &PreviewFile,
    buf: &mut Buffer,
    area: Rect,
    view: FilesView,
    annotate: bool,
) {
    let _ = p;
    let gutter = 7usize;
    for (i, segments) in file
        .lines
        .iter()
        .enumerate()
        .skip(view.scroll)
        .take(area.height as usize)
    {
        let y = area.y + (i - view.scroll) as u16;
        let line_area = Rect::new(area.x, y, area.width, 1);
        let note = file.notes.get(&i);
        let annotation = note.filter(|_| annotate).map(|n| note_text(state, n));
        if note.is_some() {
            let bg = if view.note == Some(i) {
                SELECTED_BG
            } else {
                BAR_BG
            };
            buf.set_style(line_area, Style::new().bg(bg));
        }
        let marker = match note {
            Some(n) if n.secret => Span::styled("◆ ", fg(WARN)),
            Some(_) => Span::styled("◆ ", fg(ACCENT)),
            None => Span::raw("  "),
        };
        let text: String = segments.iter().map(|s| s.text.as_str()).collect();
        let comment = is_comment(&text);
        let room = (area.width as usize).saturating_sub(gutter).saturating_sub(
            annotation
                .as_ref()
                .map_or(0, |(a, _)| a.chars().count() + 3),
        );
        let mut spans = vec![marker, Span::styled(format!("{:>4} ", i + 1), fg(FAINT))];
        let mut used = 0usize;
        for s in segments {
            if used >= room {
                break;
            }
            let left = room - used;
            let shown: String = if s.text.chars().count() > left {
                fit(&s.text, left)
            } else {
                s.text.clone()
            };
            used += shown.chars().count();
            let style = if s.filled {
                fg(ACCENT).bg(CHIP_BG)
            } else if comment {
                fg(FAINT)
            } else if note.is_some() {
                fg(WHITE)
            } else {
                fg(INK)
            };
            spans.push(Span::styled(shown, style));
        }
        put(buf, line_area, spans);
        if let Some((text, color)) = annotation {
            put_right(
                buf,
                line_area,
                vec![Span::styled(format!("{text} "), fg(color))],
            );
        }
    }
}

/// The compact reader's last line: what the marked line it is at adds.
fn status_line(
    state: &State,
    _p: &Preview,
    file: &PreviewFile,
    buf: &mut Buffer,
    area: Rect,
    view: FilesView,
    rows: u16,
) {
    let visible = view.scroll..view.scroll + rows as usize;
    let at = view
        .note
        .or_else(|| file.notes.range(visible.clone()).next().map(|(&l, _)| l))
        .filter(|l| visible.contains(l));
    let note = format!(
        " {} note{} ",
        file.notes.len(),
        if file.notes.len() == 1 { "" } else { "s" }
    );
    match at.and_then(|l| file.notes.get(&l).map(|n| (l, n))) {
        Some((line, n)) => {
            let (text, color) = note_text(state, n);
            let lead = vec![
                Span::styled("──", fg(LINE)),
                Span::styled(
                    format!(" ◆ {} ", line + 1),
                    fg(if n.secret { WARN } else { ACCENT }),
                ),
                Span::styled(format!("{text} "), fg(color)),
            ];
            let used = put(buf, area, lead);
            let rest = Rect::new(area.x + used, area.y, area.width - used, 1);
            rule(buf, rest, &note);
        }
        None if file.notes.is_empty() => rule(buf, area, ""),
        None => rule(buf, area, &note),
    }
}

// --- the name form ----------------------------------------------------------

/// Fades what is under an overlay.
fn dim(buf: &mut Buffer, area: Rect) {
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            let cell = &mut buf[(x, y)];
            cell.set_style(Style::new().fg(LINE).bg(Color::Reset));
            cell.modifier = Modifier::empty();
        }
    }
}

/// The name form's lines: the service's name and directory, what it adds as
/// that service, and how to add it.
fn name_lines<'a>(state: &'a State, form: &'a NameForm, w: usize) -> Lines<'a> {
    let input = |text: &str, focused: bool, width: usize| -> Vec<Span<'static>> {
        let style = if focused {
            bold(WHITE).bg(CHIP_BG)
        } else {
            fg(INK)
        };
        let mut spans = vec![Span::styled(format!(" {text}"), style)];
        if focused {
            spans.push(Span::styled("▏", fg(ACCENT).bg(CHIP_BG)));
        }
        let used = text.chars().count() + 1 + usize::from(focused);
        if focused && used < width {
            spans.push(Span::styled(
                " ".repeat(width - used),
                Style::new().bg(CHIP_BG),
            ));
        }
        spans
    };
    let check = |result: Result<(), String>| -> Line<'static> {
        match result {
            Ok(()) => Line::from(vec![
                Span::raw("          "),
                Span::styled("✓ ", fg(GOOD)),
                Span::styled("free", fg(FAINT)),
            ]),
            Err(err) => Line::from(vec![
                Span::raw("          "),
                Span::styled("✗ ", fg(CRIT)),
                Span::styled(fit(&err, w.saturating_sub(12)), fg(CRIT)),
            ]),
        }
    };

    let field_w = 34.min(w.saturating_sub(12));
    let mut lines: Lines = Vec::new();
    let mut name = vec![Span::styled("Name      ", fg(DIM))];
    name.extend(input(&form.name, form.field == Field::Name, field_w));
    lines.push(Line::from(name));
    lines.push(check(state.name_check()));
    lines.push(Line::default());
    let dir = format!("./{}", form.dir.trim_start_matches("./"));
    let mut folder = vec![Span::styled("Folder    ", fg(DIM))];
    folder.extend(input(&dir, form.field == Field::Dir, field_w));
    lines.push(Line::from(folder));
    if let Err(err) = state.dir_check() {
        lines.push(Line::from(vec![
            Span::raw("          "),
            Span::styled("✗ ", fg(CRIT)),
            Span::styled(fit(&err, w.saturating_sub(12)), fg(CRIT)),
        ]));
    }
    lines.push(Line::default());

    match state.previews.get(&form.id) {
        Some(Loading::Ready(p)) => {
            let (kind_w, name_w) = adds_lines(state, p, &form.name, &mut lines, w, false);
            lines.push(Line::from(vec![
                Span::styled(format!("  {}", pad("Files", kind_w)), fg(DIM)),
                Span::styled(pad(&format!("{} in {dir}", p.files.len()), name_w), fg(INK)),
                Span::styled(format!("{} lines", p.line_count()), fg(FAINT)),
            ]));
        }
        _ => lines.push(Line::styled("Loading template…", fg(FAINT))),
    }
    lines.push(Line::default());
    lines.push(Line::from(vec![
        Span::styled(format!(" ⏎ add {} ", form.name), bold(ON_ACCENT).bg(ACCENT)),
        Span::styled("   tab", bold(INK)),
        Span::styled(
            match form.field {
                Field::Name => " folder",
                Field::Dir => " name",
            },
            fg(DIM),
        ),
        Span::styled("   esc", bold(INK)),
        Span::styled(" back", fg(DIM)),
    ]));
    lines
}

fn name_dialog(state: &State, buf: &mut Buffer, area: Rect) {
    let Mode::Name(form) = &state.mode else {
        return;
    };
    let width = 76.min(area.width.saturating_sub(4));
    let inner_w = width.saturating_sub(6) as usize;
    let lines = name_lines(state, form, inner_w);
    let height = (lines.len() as u16 + 6).min(area.height.saturating_sub(2));
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height.saturating_sub(height)) / 3,
        width,
        height,
    );
    Clear.render(rect, buf);
    let block = Block::bordered()
        .border_type(BorderType::Plain)
        .border_style(fg(LINE))
        .style(Style::new().bg(PANEL_BG));
    let inner = block.inner(rect);
    block.render(rect, buf);
    let inner = Rect::new(
        inner.x + 2,
        inner.y + 1,
        inner.width.saturating_sub(4),
        inner.height.saturating_sub(2),
    );

    let title = state
        .previews
        .get(&form.id)
        .and_then(|p| match p {
            Loading::Ready(p) => Some(p.fetched.template.title.clone()),
            _ => None,
        })
        .unwrap_or_else(|| form.id.clone());
    put(
        buf,
        row(inner, 0),
        vec![
            Span::styled("Add ", fg(DIM)),
            Span::styled(title, bold(WHITE)),
        ],
    );
    put_right(
        buf,
        row(inner, 0),
        vec![Span::styled(form.id.clone(), fg(FAINT))],
    );
    let body = Rect::new(
        inner.x,
        inner.y + 2,
        inner.width,
        inner.height.saturating_sub(2),
    );
    draw_lines(buf, body, &lines);
}

fn name_screen(state: &State, buf: &mut Buffer, area: Rect) {
    let Mode::Name(form) = &state.mode else {
        return;
    };
    let title = state
        .current()
        .map(|t| t.title.clone())
        .unwrap_or_else(|| form.id.clone());
    crumb_bar(
        buf,
        row(area, 0),
        &[&title, "add"],
        vec![Span::styled(format!("{} ", form.id), fg(FAINT))],
    );
    let w = area.width.saturating_sub(4);
    let lines = name_lines(state, form, w as usize);
    draw_lines(
        buf,
        Rect::new(area.x + 2, area.y + 2, w, area.height.saturating_sub(4)),
        &lines,
    );
    key_bar(state, buf, row(area, area.height - 1));
}

// --- overlays ---------------------------------------------------------------

fn language_menu(state: &State, buf: &mut Buffer, area: Rect, cursor: usize) {
    let width = 30u16.min(area.width);
    let height = (LANGS.len() as u16 + 1) + 2;
    let rect = Rect::new(
        area.x + area.width - width - 1,
        area.y + 2,
        width,
        height.min(area.height.saturating_sub(3)),
    );
    Clear.render(rect, buf);
    let block = Block::bordered()
        .border_style(fg(LINE))
        .style(Style::new().bg(PANEL_BG))
        .title(Span::styled(" language ", fg(DIM)));
    let inner = block.inner(rect);
    block.render(rect, buf);

    let entries = std::iter::once(None).chain(LANGS.iter().map(|&l| Some(l)));
    for (i, lang) in entries.enumerate().take(inner.height as usize) {
        let line = row(inner, i as u16);
        let chosen = state.lang.as_deref() == lang;
        let here = i == cursor;
        if here {
            buf.set_style(line, Style::new().bg(CHIP_BG));
        }
        let label = format!(
            "{} {}",
            if chosen { "✓" } else { " " },
            lang.unwrap_or("any")
        );
        let style = if here { bold(ACCENT) } else { fg(INK) };
        put(buf, line, vec![Span::styled(format!(" {label}"), style)]);
        put_right(
            buf,
            line,
            vec![Span::styled(
                format!("{} ", state.count_in(lang)),
                fg(if here { ACCENT } else { DIM }),
            )],
        );
    }
}

fn help(buf: &mut Buffer, area: Rect) {
    const KEYS: [(&str, &str); 13] = [
        ("↑ ↓", "move through list"),
        ("tab  shift-tab", "next or previous category"),
        ("1  2  3", "Integrations, Frameworks, Examples"),
        ("/", "search: type to filter, ⏎ to match by description"),
        ("l", "filter by language"),
        ("x", "show all languages"),
        ("→", "view template files"),
        ("n", "in files: jump to next annotated line"),
        ("⏎", "use template: name and add service"),
        ("←  esc", "back"),
        ("esc", "in list: clear search, then quit"),
        ("q", "quit"),
        ("?", "toggle help"),
    ];
    let width = 80u16.min(area.width.saturating_sub(2));
    let height = (KEYS.len() as u16 + 4).min(area.height.saturating_sub(2));
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 3,
        width,
        height,
    );
    Clear.render(rect, buf);
    let block = Block::bordered()
        .border_style(fg(LINE))
        .style(Style::new().bg(PANEL_BG))
        .title(Span::styled(" keys ", fg(DIM)));
    let inner = block.inner(rect);
    block.render(rect, buf);
    for (i, (key, what)) in KEYS
        .iter()
        .enumerate()
        .take(inner.height.saturating_sub(1) as usize)
    {
        put(
            buf,
            Rect::new(
                inner.x + 1,
                inner.y + 1 + i as u16,
                inner.width.saturating_sub(2),
                1,
            ),
            vec![
                Span::styled(pad(key, 16), bold(INK)),
                Span::styled(what.to_string(), fg(DIM)),
            ],
        );
    }
}

// --- the key bar ------------------------------------------------------------

fn key_bar(state: &State, buf: &mut Buffer, area: Rect) {
    buf.set_style(area, Style::new().bg(BAR_BG));
    let compact = state.compact;
    let keys: Vec<(&str, &str)> = match &state.mode {
        Mode::Browse | Mode::Help => {
            let mut keys = vec![
                ("↑↓", "move"),
                ("⏎", if compact { "use" } else { "use this" }),
                ("→", if compact { "details" } else { "files" }),
                ("/", "search"),
                ("tab", if compact { "category" } else { "next category" }),
                ("l", if compact { "lang" } else { "language" }),
            ];
            if !compact {
                keys.push(("?", "help"));
            }
            if state.search.is_some() || !state.query.is_empty() {
                keys.push(("esc", "clear"));
            } else {
                keys.push(("esc", "quit"));
            }
            keys
        }
        Mode::Typing => vec![
            ("⏎", "match by description"),
            ("↑↓", "move"),
            ("tab", "category"),
            ("esc", "clear"),
        ],
        Mode::Language { .. } => vec![
            ("↑↓", "pick"),
            ("⏎", "done"),
            ("x", "any language"),
            ("esc", "close"),
        ],
        Mode::Details => vec![
            ("↑↓", "next template"),
            ("⏎", "use"),
            ("tab", "view files"),
            ("←", "back"),
        ],
        Mode::Files(_) => vec![
            ("↑↓", "scroll"),
            ("tab", "next file"),
            ("n", "next note"),
            ("⏎", if compact { "use" } else { "use this" }),
            ("←", "back"),
        ],
        Mode::Name(_) => vec![("⏎", "add"), ("tab", "next field"), ("esc", "back")],
    };
    let mut spans = vec![Span::raw(" ")];
    for (i, (key, what)) in keys.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(key.to_string(), bold(INK)));
        spans.push(Span::styled(format!(" {what}"), fg(DIM)));
    }
    let used = put(buf, area, spans);

    if matches!(state.mode, Mode::Browse | Mode::Typing) && !compact {
        let shown = state.visible(state.tab).len();
        let mut right = String::new();
        if shown > 0 {
            right = format!("{} of {shown}", state.index() + 1);
        }
        if state.lang.is_some() {
            right.push_str(" · x clears language");
        }
        let right = format!("{right} ");
        if used as usize + right.chars().count() + 2 <= area.width as usize {
            put_right(buf, area, vec![Span::styled(right, fg(DIM))]);
        }
    }
    let _ = INFO;
}

#[cfg(test)]
mod tests {
    use super::super::preview;
    use super::super::state::{Context, State};
    use super::*;
    use crate::service::catalog::tests::template;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn renamed_replaces_once() {
        // A name without hyphens: both forms match, and `to` contains `from`.
        assert_eq!(renamed("/django", "django", "django2"), "/django2");
        assert_eq!(renamed("django", "django", "django2"), "django2");
        assert_eq!(
            renamed("http /my-notes, my_notes", "my-notes", "my-notes2"),
            "http /my-notes2, my_notes2"
        );
    }

    fn state() -> (State, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let mut stripe = template(
            "typescript-stripe",
            "Stripe Checkout Payments",
            "typescript",
            "integration",
        );
        stripe.tags = vec!["postgres".into(), "secrets".into()];
        let ctx = Context {
            app_root: tmp.path().to_path_buf(),
            cwd: tmp.path().to_path_buf(),
            existing: Default::default(),
            name: None,
            dir: None,
        };
        let (state, _) = State::new(
            &[
                stripe,
                template("python-fastapi", "FastAPI Notes API", "python", "framework"),
            ],
            ctx,
            None,
            None,
            None,
        );
        (state, tmp)
    }

    fn screen(state: &mut State, w: u16, h: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|frame| render(state, frame, 0)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(w as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>() + "\n")
            .collect()
    }

    fn with_preview(state: &mut State) {
        let fetched = encore_platform::service_templates::FetchedTemplate {
            template: state.current().unwrap().clone(),
            files: vec![
                encore_platform::service_templates::TemplateFile {
                    path: "index.ts".into(),
                    contents: "// Payments.\nconst service = \"{{name}}\";\n".into(),
                    executable: false,
                },
                encore_platform::service_templates::TemplateFile {
                    path: "encore.service.json".into(),
                    contents: r#"{"name": "{{name}}"}"#.into(),
                    executable: false,
                },
            ],
        };
        let sdk = crate::service::setup::Sdk {
            version: "2.0.0".into(),
            source: crate::service::setup::SdkSource::Released,
        };
        let p = preview::build(fetched, "stripe", &sdk);
        state
            .previews
            .insert("typescript-stripe".into(), Loading::Ready(p));
    }

    #[test]
    fn wide_shows_tabs_list_and_preview_side_by_side() {
        let (mut s, _tmp) = state();
        with_preview(&mut s);
        let text = screen(&mut s, 140, 36);
        assert!(!s.compact);
        for expected in [
            " Integrations 1 ",
            "Frameworks 1",
            "Examples 0",
            "2 templates",
            "/ search",
            "lang  any ▾",
            "▌ Stripe Checkout Payments",
            "postgres · secrets",
            "integration · typescript",
            "ADDS",
            "FILES 2 · 3 lines",
            "├─ encore.service.json",
            "└─ index.ts",
            "tab next category",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
    }

    #[test]
    fn compact_shows_the_list_with_a_summary_under_it() {
        let (mut s, _tmp) = state();
        with_preview(&mut s);
        let text = screen(&mut s, 80, 24);
        assert!(s.compact);
        assert!(text.contains("1 of 1"), "{text}");
        assert!(text.contains("  adds "), "{text}");
        assert!(text.contains("l lang: any"), "{text}");
        assert!(!text.contains("FILES"), "{text}");

        // → opens the details, then tab the files, with the name filled in.
        s.handle(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        let text = screen(&mut s, 80, 24);
        assert!(text.contains("FILES"), "{text}");
        s.handle(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        s.handle(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let text = screen(&mut s, 80, 24);
        assert!(text.contains("const service = \"stripe\";"), "{text}");
        assert!(text.contains("file 2 of 2"), "{text}");
    }

    #[test]
    fn a_service_secret_with_a_value_reads_as_set() {
        let (mut s, _tmp) = state();
        s.secrets = vec![("ApiKey".into(), Some("stripe".into()))];
        let note = |service: Option<&str>| preview::Note {
            kind: "Secret",
            name: "ApiKey".into(),
            secret: true,
            service: service.map(str::to_owned),
        };
        assert_eq!(note_text(&s, &note(Some("stripe"))).0, "secret · set");
        // The app-wide secret of that name has no value.
        assert_eq!(note_text(&s, &note(None)).0, "secret · not set");
    }

    #[test]
    fn the_name_form_says_what_is_wrong() {
        let (mut s, _tmp) = state();
        with_preview(&mut s);
        s.handle(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let text = screen(&mut s, 140, 36);
        assert!(text.contains("Add Stripe Checkout Payments"), "{text}");
        assert!(text.contains("✓ free"), "{text}");
        assert!(text.contains("⏎ add stripe"), "{text}");
        s.handle(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE));
        let text = screen(&mut s, 140, 36);
        assert!(
            text.contains("✗ \"stripe-\" is not a valid service name"),
            "{text}"
        );
    }
}
