//! Text from a deploy, made safe to print to a terminal.
//!
//! A deploy's logs, and its commit's message, are written by whoever wrote the
//! app's code, and the person running `encore deploy` reads them in their
//! terminal. Printed as they are, an escape sequence in them would be obeyed
//! rather than shown: moving the cursor to overwrite what came before, setting
//! a hyperlink, writing to the clipboard. So everything that a terminal acts on
//! is taken out, except colours — the one thing a build's output routinely
//! carries and a reader wants kept — and those only where the output is styled
//! at all.

/// The ASCII escape, which starts every sequence a terminal acts on.
const ESC: char = '\u{1b}';

/// `text` with every control character and escape sequence removed, except
/// newlines and tabs, and colours when `colors` is set — see [`is_colour`].
/// Text that keeps any ends with a reset, so its styling stops where it does.
pub(crate) fn inert(text: &str, colors: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut styled = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ESC => match chars.peek() {
                // A control sequence: parameters, intermediates, a final byte.
                Some('[') => {
                    chars.next();
                    let mut sequence = String::from("\u{1b}[");
                    let mut last = None;
                    for c in chars.by_ref() {
                        sequence.push(c);
                        if ('\u{40}'..='\u{7e}').contains(&c) {
                            last = Some(c);
                            break;
                        }
                        // Not a parameter or an intermediate: a malformed
                        // sequence, which ends here, dropped.
                        if !('\u{20}'..='\u{3f}').contains(&c) {
                            break;
                        }
                    }
                    let params = &sequence[2..sequence.len() - 1];
                    if colors && last == Some('m') && is_colour(params) {
                        out.push_str(&sequence);
                        styled = true;
                    }
                }
                // An operating system command, a device control string and
                // their kin, which run to a string terminator: hyperlinks,
                // titles, clipboard writes.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == ESC && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // Any other escape is two characters.
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\n' | '\t' => out.push(c),
            // The other C0 controls (a carriage return included, which lets a
            // line overwrite itself), DEL, and the C1 controls — which some
            // terminals take as escapes of their own.
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    if styled {
        out.push_str("\u{1b}[0m");
    }
    out
}

/// Whether an SGR sequence's parameters only set colours and emphasis: the
/// 8 and 16 colours, 256-colour and RGB ones, bold, dim, italic, underline,
/// and the resets of each. Not conceal, which would hide the text, nor blink
/// or reverse video, nor the colon-separated forms, which terminals disagree
/// on.
fn is_colour(params: &str) -> bool {
    let Some(params) = params
        .split(';')
        .map(|p| {
            if p.is_empty() {
                Some(0)
            } else {
                p.parse::<u16>().ok()
            }
        })
        .collect::<Option<Vec<u16>>>()
    else {
        return false;
    };
    let mut params = params.into_iter();
    while let Some(p) = params.next() {
        match p {
            0..=4 | 22..=24 | 30..=37 | 39 | 40..=47 | 49 | 90..=97 | 100..=107 => {}
            38 | 48 => {
                let channels = match params.next() {
                    Some(5) => 1,
                    Some(2) => 3,
                    _ => return false,
                };
                for _ in 0..channels {
                    if !params.next().is_some_and(|c| c <= 255) {
                        return false;
                    }
                }
            }
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_unchanged() {
        let text = "compiling api\n\tdone — 3 files, ✓";
        assert_eq!(inert(text, true), text);
        assert_eq!(inert(text, false), text);
    }

    #[test]
    fn colours_are_kept_only_where_styled() {
        let text = "\u{1b}[1;31merror\u{1b}[0m: nope";
        assert_eq!(inert(text, true), format!("{text}\u{1b}[0m"));
        assert_eq!(inert(text, false), "error: nope");
        for colour in [
            "\u{1b}[m",
            "\u{1b}[38;5;208m",
            "\u{1b}[48;2;10;20;30m",
            "\u{1b}[2;3;4;97;100m",
        ] {
            assert_eq!(
                inert(&format!("{colour}x"), true),
                format!("{colour}x\u{1b}[0m")
            );
        }
    }

    /// Styling that would hide or disguise text is not colour, and goes.
    #[test]
    fn styling_other_than_colour_is_removed() {
        for sgr in [
            "\u{1b}[8m",           // conceal
            "\u{1b}[31;8m",        // conceal, behind a colour
            "\u{1b}[5m",           // blink
            "\u{1b}[7m",           // reverse video
            "\u{1b}[38;5;999m",    // no such colour
            "\u{1b}[38;2;1;2m",    // too few channels
            "\u{1b}[38:2::1:2:3m", // the colon form
        ] {
            assert_eq!(inert(&format!("{sgr}hidden"), true), "hidden", "{sgr:?}");
        }
    }

    #[test]
    fn what_a_terminal_would_act_on_is_removed() {
        for (text, shown) in [
            // Cursor up and erase the line: hiding what came before.
            ("ok\u{1b}[1A\u{1b}[2Kforged", "okforged"),
            // A hyperlink, terminated by BEL and by ST.
            (
                "\u{1b}]8;;https://evil.example\u{7}click\u{1b}]8;;\u{7}",
                "click",
            ),
            ("\u{1b}]8;;https://evil.example\u{1b}\\click", "click"),
            // A clipboard write.
            ("\u{1b}]52;c;ZXZpbA==\u{7}text", "text"),
            // A carriage return overwriting the line.
            ("safe\rforged", "safeforged"),
            // A bell, DEL, a C1 CSI, and a two-character escape.
            ("a\u{7}b\u{7f}c\u{9b}31md\u{1b}ce", "abc31mde"),
            // A sequence cut off at the end of the text.
            ("tail\u{1b}[31", "tail"),
            ("tail\u{1b}", "tail"),
        ] {
            assert_eq!(inert(text, true), shown, "{text:?}");
        }
    }
}
