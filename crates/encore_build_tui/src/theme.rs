//! The Build TUI palette: Encore violet as the single accent, semantic status
//! colors kept separate from it. Truecolor; terminals without it degrade to the
//! nearest ANSI color automatically. Mirrors `encore_run_tui`'s theme,
//! including its light counterpart: the palette is written for a dark
//! background, and on a light one ([`detect`]) each drawn frame is translated
//! ([`adapt`]).

use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};

use crate::event::BuildState;

pub const ACCENT: Color = Color::Rgb(0xB4, 0x9D, 0xFF); // Encore violet
pub const INK: Color = Color::Rgb(0xD6, 0xD6, 0xE4);
pub const DIM: Color = Color::Rgb(0x8A, 0x88, 0x9C);
pub const FAINT: Color = Color::Rgb(0x5A, 0x59, 0x70);
pub const GOOD: Color = Color::Rgb(0x5F, 0xD9, 0x8A);
pub const WARN: Color = Color::Rgb(0xF3, 0xC2, 0x4B);
pub const CRIT: Color = Color::Rgb(0xFF, 0x7D, 0x7D);

/// Whether the terminal's background is light, as [`detect`] found it.
static LIGHT: AtomicBool = AtomicBool::new(false);

/// Asks the terminal whether its background is light, for [`adapt`]. Called
/// once before the TUI reads input: the terminal answers on stdin. A terminal
/// that doesn't answer is taken to be dark.
pub fn detect() {
    let light = matches!(
        terminal_colorsaurus::theme_mode(terminal_colorsaurus::QueryOptions::default()),
        Ok(terminal_colorsaurus::ThemeMode::Light)
    );
    LIGHT.store(light, Ordering::Relaxed);
}

/// Translates a drawn frame to the light palette when the terminal is light.
pub fn adapt(buf: &mut Buffer) {
    if !LIGHT.load(Ordering::Relaxed) {
        return;
    }
    for cell in &mut buf.content {
        cell.fg = light(cell.fg);
        cell.bg = light(cell.bg);
    }
}

/// A palette color's counterpart on a light background, darker so it keeps its
/// contrast. The same values as `encore_run_tui`'s.
fn light(color: Color) -> Color {
    match color {
        ACCENT => Color::Rgb(0x69, 0x41, 0xE0),
        INK => Color::Rgb(0x2E, 0x2C, 0x3B),
        DIM => Color::Rgb(0x5E, 0x5B, 0x70),
        FAINT => Color::Rgb(0x8E, 0x8B, 0xA0),
        GOOD => Color::Rgb(0x16, 0x79, 0x4A),
        WARN => Color::Rgb(0x8F, 0x5F, 0x00),
        CRIT => Color::Rgb(0xC4, 0x30, 0x2B),
        other => other,
    }
}

pub fn dim() -> Style {
    Style::default().fg(DIM)
}

pub fn faint() -> Style {
    Style::default().fg(FAINT)
}

pub fn accent() -> Style {
    Style::default().fg(ACCENT)
}

pub fn bold(color: Color) -> Style {
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

/// The color of a service's status glyph / label.
pub fn state_color(state: BuildState) -> Color {
    match state {
        BuildState::Done => GOOD,
        BuildState::Building | BuildState::Packaging => WARN,
        BuildState::Failed => CRIT,
        BuildState::Cancelled => DIM,
        BuildState::Pending => FAINT,
    }
}

/// The glyph for a service's status.
pub fn state_glyph(state: BuildState) -> &'static str {
    match state {
        BuildState::Done => "✓",
        BuildState::Building => "◐",
        BuildState::Packaging => "◑",
        BuildState::Failed => "✗",
        BuildState::Cancelled => "◌",
        BuildState::Pending => "○",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every palette color has a light counterpart, or it would draw its dark
    /// self on a light terminal.
    #[test]
    fn every_color_has_a_light_counterpart() {
        for color in [ACCENT, INK, DIM, FAINT, GOOD, WARN, CRIT] {
            assert_ne!(light(color), color, "{color:?} has no light counterpart");
        }
        assert_eq!(light(Color::Reset), Color::Reset);
    }
}
