//! The Run TUI palette: Encore violet as the single accent, semantic status
//! colors kept separate from it. Truecolor; terminals without it degrade to the
//! nearest ANSI color automatically.
//!
//! The palette is written for a dark background. On a light one ([`detect`]),
//! each drawn frame is translated to its light counterpart ([`adapt`]), so the
//! views name one set of colors whichever the terminal is.

use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};

use crate::event::{LogLevel, UnitState};

pub const ACCENT: Color = Color::Rgb(0xB4, 0x9D, 0xFF); // Encore violet
pub const WHITE: Color = Color::Rgb(0xFF, 0xFF, 0xFF);
pub const INK: Color = Color::Rgb(0xD6, 0xD6, 0xE4);
pub const DIM: Color = Color::Rgb(0x8A, 0x88, 0x9C);
pub const FAINT: Color = Color::Rgb(0x5A, 0x59, 0x70);
pub const GOOD: Color = Color::Rgb(0x5F, 0xD9, 0x8A);
pub const WARN: Color = Color::Rgb(0xF3, 0xC2, 0x4B);
pub const CRIT: Color = Color::Rgb(0xFF, 0x7D, 0x7D);
pub const INFO: Color = Color::Rgb(0x5F, 0xE3, 0xD0);
/// Tree lines and rules: structure, not content.
pub const LINE: Color = Color::Rgb(0x3E, 0x3D, 0x50);
/// A latency bar with nothing to say for itself.
pub const BAR: Color = Color::Rgb(0x4A, 0x48, 0x60);
/// The part of a latency bar spent waiting for a cold start.
pub const COLD: Color = Color::Rgb(0x6B, 0x5A, 0x33);
/// The key bar's background — a shade off the terminal's own, so the bar reads
/// as a fixture rather than as the last line of the feed.
pub const BAR_BG: Color = Color::Rgb(0x23, 0x22, 0x2E);
/// The background of a banner asking for something to be done: a shade of
/// the warning color, dark enough for text to stay readable on it.
pub const NOTICE_BG: Color = Color::Rgb(0x33, 0x2B, 0x14);
/// Trace bars, one color per service in order of first appearance, wrapping.
/// No red: that is for failures.
pub const SERVICES: [Color; 6] = [ACCENT, INFO, BLUE, PINK, ORANGE, LIME];
const BLUE: Color = Color::Rgb(0x7A, 0xB8, 0xFF);
const PINK: Color = Color::Rgb(0xFF, 0x9E, 0xD8);
const ORANGE: Color = Color::Rgb(0xFF, 0xB8, 0x6B);
const LIME: Color = Color::Rgb(0xB8, 0xE0, 0x6B);
/// The selected row's background.
pub const SELECTED_BG: Color = Color::Rgb(0x2B, 0x29, 0x40);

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

/// A palette color's counterpart on a light background: darker for text and
/// marks, so they keep their contrast; pale for backgrounds, rules and bars,
/// so they stay in the background. Anything else is left as it is.
fn light(color: Color) -> Color {
    match color {
        ACCENT => Color::Rgb(0x69, 0x41, 0xE0),
        WHITE => Color::Rgb(0x15, 0x14, 0x1C),
        INK => Color::Rgb(0x2E, 0x2C, 0x3B),
        DIM => Color::Rgb(0x5E, 0x5B, 0x70),
        FAINT => Color::Rgb(0x8E, 0x8B, 0xA0),
        GOOD => Color::Rgb(0x16, 0x79, 0x4A),
        WARN => Color::Rgb(0x8F, 0x5F, 0x00),
        CRIT => Color::Rgb(0xC4, 0x30, 0x2B),
        INFO => Color::Rgb(0x0B, 0x74, 0x68),
        BLUE => Color::Rgb(0x25, 0x63, 0xC9),
        PINK => Color::Rgb(0xB8, 0x30, 0x7F),
        ORANGE => Color::Rgb(0xB0, 0x5A, 0x0A),
        LIME => Color::Rgb(0x52, 0x80, 0x0F),
        LINE => Color::Rgb(0xC8, 0xC5, 0xD6),
        BAR => Color::Rgb(0xB4, 0xB0, 0xC8),
        COLD => Color::Rgb(0xD8, 0xB8, 0x68),
        BAR_BG => Color::Rgb(0xEF, 0xEE, 0xF5),
        NOTICE_BG => Color::Rgb(0xFB, 0xF0, 0xCF),
        SELECTED_BG => Color::Rgb(0xE7, 0xE3, 0xFA),
        other => other,
    }
}

pub fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

pub fn ink() -> Style {
    fg(INK)
}

pub fn dim() -> Style {
    fg(DIM)
}

pub fn faint() -> Style {
    fg(FAINT)
}

pub fn accent() -> Style {
    fg(ACCENT)
}

pub fn line() -> Style {
    fg(LINE)
}

pub fn bold(color: Color) -> Style {
    fg(color).add_modifier(Modifier::BOLD)
}

/// The color of a unit's status dot / label.
pub fn unit_color(state: UnitState) -> Color {
    match state {
        UnitState::Active => GOOD,
        UnitState::Building | UnitState::Starting | UnitState::Reloading => WARN,
        UnitState::Failed => CRIT,
        UnitState::Stopping => DIM,
        UnitState::Inactive => FAINT,
    }
}

/// The glyph for a unit's status dot: `○` cold, `◍` on its way up, `●` up.
pub fn unit_glyph(state: UnitState) -> &'static str {
    match state {
        UnitState::Active => "●",
        UnitState::Building | UnitState::Starting => "◍",
        UnitState::Reloading => "⟳",
        UnitState::Failed => "✗",
        UnitState::Stopping => "◌",
        UnitState::Inactive => "○",
    }
}

/// The color for an HTTP-ish status code.
pub fn status_color(status: u32) -> Color {
    match status {
        0 => CRIT,
        s if s >= 500 => CRIT,
        s if s >= 400 => WARN,
        _ => GOOD,
    }
}

pub fn level_color(level: LogLevel) -> Color {
    match level {
        LogLevel::Error => CRIT,
        LogLevel::Warn => WARN,
        LogLevel::Info => INFO,
        LogLevel::Debug => DIM,
        LogLevel::Trace => FAINT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every palette color has a light counterpart, or it would draw its dark
    /// self on a light terminal.
    #[test]
    fn every_color_has_a_light_counterpart() {
        let palette = [
            ACCENT,
            WHITE,
            INK,
            DIM,
            FAINT,
            GOOD,
            WARN,
            CRIT,
            INFO,
            LINE,
            BAR,
            COLD,
            BAR_BG,
            NOTICE_BG,
            SELECTED_BG,
        ];
        for color in palette.into_iter().chain(SERVICES) {
            assert_ne!(light(color), color, "{color:?} has no light counterpart");
        }
        assert_eq!(light(Color::Reset), Color::Reset);
    }
}
