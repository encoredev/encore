//! What a process prints, made plain for the TUI's cells.
//!
//! A service's output is its own: a program that colors its logs (Rust's
//! `tracing`, a dev server) prints ANSI escape sequences, and a process's
//! lines reach the TUI as they were printed. Ratatui draws text into cells,
//! where an escape sequence is not a style but characters: the terminal
//! shows `[2m…[0m` around every word. So the TUI takes such text plain,
//! as it takes the daemon's diagnostics.

use crate::event::RunEvent;

/// Makes the text in `event` that a process printed plain.
pub(crate) fn event(event: &mut RunEvent) {
    match event {
        RunEvent::Output(out) => text(&mut out.line),
        RunEvent::Log(log) => {
            text(&mut log.message);
            for (key, value) in &mut log.fields {
                text(key);
                text(value);
            }
        }
        RunEvent::Problem(problem) => {
            text(&mut problem.summary);
            text(&mut problem.detail);
        }
        _ => {}
    }
}

/// Removes ANSI escape sequences, and every other control character but a
/// newline and a tab, from `s`.
///
/// It reads `s` as a terminal's parser does (the VT500 parser, after
/// ECMA-48), so a sequence that is cut short or malformed ends where a
/// terminal would end it, and no text is lost to it: ESC starts a new
/// sequence wherever it is, CAN and SUB cancel the one under way, and a
/// newline or tab inside a sequence is still a newline or tab.
pub(crate) fn text(s: &mut String) {
    if !s.contains(|c: char| c.is_control() && c != '\n' && c != '\t') {
        return;
    }
    let mut out = String::with_capacity(s.len());
    let mut state = State::Ground;
    for c in s.chars() {
        state = match (state, c) {
            // What ends or starts a sequence in any state.
            (_, CAN | SUB | ST) => State::Ground,
            (_, ESC) => State::Escape {
                intermediates: false,
            },
            (_, CSI) => State::Csi,
            (_, OSC) => State::String { bel_ends: true },
            (_, DCS | SOS | PM | APC) => State::String { bel_ends: false },
            (_, '\u{80}'..='\u{9f}') => State::Ground,

            (State::Ground, '\n' | '\t') => {
                out.push(c);
                State::Ground
            }
            (State::Ground, c) if c.is_control() => State::Ground,
            (State::Ground, c) => {
                out.push(c);
                State::Ground
            }

            // ESC: intermediates, up to a final byte, unless it opens a
            // control sequence or a control string.
            (
                State::Escape {
                    intermediates: false,
                },
                '[',
            ) => State::Csi,
            (
                State::Escape {
                    intermediates: false,
                },
                ']',
            ) => State::String { bel_ends: true },
            (
                State::Escape {
                    intermediates: false,
                },
                'P' | 'X' | '^' | '_',
            ) => State::String { bel_ends: false },
            (State::Escape { .. }, ' '..='/') => State::Escape {
                intermediates: true,
            },
            (State::Escape { .. }, '0'..='~') => State::Ground,
            // CSI (colors, cursor movement): parameters and intermediates,
            // up to a final byte.
            (State::Csi, '@'..='~') => State::Ground,
            // A C0 control inside a sequence is carried out, as on its own;
            // the sequence goes on after it.
            (state @ (State::Escape { .. } | State::Csi), c) if c.is_ascii_control() => {
                if matches!(c, '\n' | '\t') {
                    out.push(c);
                }
                state
            }
            (State::Csi, _) => State::Csi,
            (State::Escape { .. }, _) => State::Ground,

            // OSC (a title, a hyperlink), DCS, SOS, PM, APC: a string, up to
            // ST (`ESC \`, taken above as an escape sequence), or for OSC,
            // as xterm has it, BEL.
            (State::String { bel_ends: true }, BEL) => State::Ground,
            (state @ State::String { .. }, _) => state,
        };
    }
    *s = out;
}

#[derive(Clone, Copy)]
enum State {
    /// Text.
    Ground,
    /// After ESC; `intermediates` once one is read.
    Escape { intermediates: bool },
    /// A control sequence.
    Csi,
    /// A control string; for OSC, BEL ends it as ST does.
    String { bel_ends: bool },
}

const BEL: char = '\x07';
/// Cancel and Substitute: either ends a sequence before its end, so the
/// text after it is text again.
const CAN: char = '\x18';
const SUB: char = '\x1a';
const ESC: char = '\x1b';
// The C1 controls that open or end a sequence, as one character each.
const DCS: char = '\u{90}';
const SOS: char = '\u{98}';
const CSI: char = '\u{9b}';
const ST: char = '\u{9c}';
const OSC: char = '\u{9d}';
const PM: char = '\u{9e}';
const APC: char = '\u{9f}';

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(s: &str) -> String {
        let mut s = s.to_string();
        text(&mut s);
        s
    }

    #[test]
    fn colors_are_taken_out() {
        // As Rust's `tracing` prints a line.
        let line = "\x1b[2m2026-11-30T12:20:05.014926Z\x1b[0m \x1b[32m INFO\x1b[0m \
                    \x1b[2mcodestream_server::service\x1b[0m\x1b[2m:\x1b[0m request \
                    \x1b[3mrequest_id\x1b[0m\x1b[2m=\x1b[0m7fa3eb685d048bf9";
        assert_eq!(
            plain(line),
            "2026-11-30T12:20:05.014926Z  INFO codestream_server::service: request \
             request_id=7fa3eb685d048bf9"
        );
        assert_eq!(plain("\x1b[38;5;208mx\x1b[m"), "x");
        assert_eq!(plain("\u{9b}1;31mx"), "x");
    }

    #[test]
    fn a_title_or_hyperlink_is_taken_out_with_what_it_carries() {
        assert_eq!(plain("a\x1b]0;title\x07b"), "ab");
        assert_eq!(plain("\x1b]8;;http://x/\x1b\\link\x1b]8;;\x1b\\"), "link");
    }

    #[test]
    fn other_control_characters_go_and_newlines_and_tabs_stay() {
        assert_eq!(plain("a\rb\x08c\x00d"), "abcd");
        assert_eq!(plain("a\tb\nc"), "a\tb\nc");
        assert_eq!(plain("\x1b(Bx\x1b7y"), "xy");
    }

    #[test]
    fn a_canceled_sequence_ends_where_it_is_canceled() {
        assert_eq!(plain("\x1b[31\x18RED"), "RED");
        assert_eq!(plain("\x1b[31\x1aRED"), "RED");
        assert_eq!(plain("\u{9b}31\x18RED"), "RED");
        assert_eq!(plain("\x1b]0;title\x18RED"), "RED");
        assert_eq!(plain("\x1b(\x18RED"), "RED");
    }

    #[test]
    fn an_escape_inside_a_sequence_starts_a_new_one() {
        assert_eq!(plain("\x1b[31\x1b[0mERROR"), "ERROR");
        assert_eq!(plain("\x1b]0;title\x1b[0mERROR"), "ERROR");
    }

    #[test]
    fn a_newline_or_tab_inside_a_sequence_stays() {
        assert_eq!(plain("\x1b[31\n mERROR"), "\nERROR");
        assert_eq!(plain("\x1b(\tBx"), "\tx");
    }

    #[test]
    fn only_an_osc_ends_at_bel() {
        assert_eq!(plain("a\x1bPmeta\x07tail\x1b\\b"), "ab");
        assert_eq!(plain("a\x1b_meta\x07tail\u{9c}b"), "ab");
        assert_eq!(plain("a\u{9d}0;title\x07b"), "ab");
    }

    #[test]
    fn text_with_nothing_to_take_out_is_left_alone() {
        assert_eq!(plain("plain — ünïcode [2m"), "plain — ünïcode [2m");
        // A sequence cut off at the end of the line is dropped.
        assert_eq!(plain("x\x1b[3"), "x");
        assert_eq!(plain("x\x1b"), "x");
    }
}
