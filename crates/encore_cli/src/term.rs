//! Talking to a terminal, on top of [`console`] and `dialoguer`.
//!
//! The hard parts are theirs: colour detection that honours the clicolors spec
//! and dumb terminals, echo-off secret entry that works on Windows as well as
//! unix, cursor control that does not hard-code ANSI escapes. What is here is
//! the little they do not cover — [`read_secret`] handles the piped case, where
//! `console` returns an empty string, and [`Spinner`] is a progress widget it
//! has none of — plus the wrappers that name which stream a decision is about
//! and give every prompt the same look.
//!
//! Styling itself comes straight from `console`: reach for [`console::style`]
//! rather than adding wrappers here.

use std::io::{self, IsTerminal, Read};
use std::time::Duration;

use console::Term;

pub mod status;

/// A tick for a completed action.
///
/// Always the glyph, as `→` and `✗` beside it are. An `Emoji` with an empty
/// fallback left every `"{TICK} done"` line with no mark and a leading space
/// wherever `console` took the terminal not to draw emoji — any Windows console
/// outside Windows Terminal, or a Linux `LANG` without UTF-8.
pub const TICK: &str = "✓";

/// `s` with its control characters (C0, DEL, C1) escaped, for printing text
/// the app wrote — a doc comment, a metric's labels — without letting it
/// drive the terminal: clear the screen, move the cursor, open a link.
pub fn escape_controls(s: &str) -> String {
    escape_controls_inner(s, false)
}

/// Preserve line breaks and indentation in remote Markdown and source files.
pub fn escape_multiline(s: &str) -> String {
    escape_controls_inner(s, true)
}

fn escape_controls_inner(s: &str, multiline: bool) -> String {
    if !s.chars().any(char::is_control) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' if multiline && chars.peek() == Some(&'\n') => continue,
            '\n' | '\t' if multiline => out.push(c),
            c if c.is_control() => out.extend(c.escape_default()),
            c => out.push(c),
        }
    }
    out
}

/// Whether there is a terminal to ask questions on.
///
/// **stdin**, not stdout or stderr: the answer arrives on stdin, so stdin is
/// what has to be a terminal. A prompt nobody can see is a hang, and a hang is
/// the worst failure a scriptable command has.
pub fn interactive() -> bool {
    std::io::stdin().is_terminal()
}

/// Whether to colour output bound for stdout.
///
/// Follows the [clicolors spec](https://bixense.com/clicolors/) as `console`
/// implements it: `CLICOLOR=0` disables, `CLICOLOR_FORCE` enables regardless of
/// whether the stream is a terminal, `NO_COLOR` disables, and `TERM=dumb` is
/// respected.
pub fn colors_enabled_stdout() -> bool {
    console::colors_enabled()
}

/// Whether to colour output bound for stderr.
///
/// Also what the CLI reports to the daemon for output the daemon produces: it
/// cannot see this terminal, so the decision has to be made here and sent.
pub fn colors_enabled_stderr() -> bool {
    console::colors_enabled_stderr()
}

/// The theme every prompt shares, so they look like one another and like the
/// rest of the CLI's output.
pub fn theme() -> dialoguer::theme::ColorfulTheme {
    dialoguer::theme::ColorfulTheme::default()
}

/// Logs why a prompt produced no answer and yields `None`.
///
/// Not surfaced directly: what the user sees is the error naming the flag that
/// would have answered it, which is actionable where "the terminal returned
/// EIO" is not.
pub fn unanswered<T>(what: &str, err: impl std::fmt::Display) -> Option<T> {
    tracing::debug!(prompt = what, error = %err, "prompt produced no answer");
    None
}

/// What a yes/no question came back with.
///
/// Three answers rather than two, because "no" and "there was nobody to ask"
/// call for different things: a person who declined has been served, where a
/// script that reached a prompt it cannot answer has to be told about the flag
/// that would have answered it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    NobodyToAsk,
}

/// Puts a yes/no question, defaulting to no — the answer that changes nothing.
/// `what` names the question in the logs.
pub fn confirm(what: &str, prompt: &str) -> Answer {
    ask(what, prompt, false)
}

/// The same, where Enter alone should mean yes because the question is a step
/// in something the user has already asked for.
pub fn confirm_expecting_yes(what: &str, prompt: &str) -> Answer {
    ask(what, prompt, true)
}

fn ask(what: &str, prompt: &str, default: bool) -> Answer {
    if !interactive() {
        return Answer::NobodyToAsk;
    }
    match dialoguer::Confirm::with_theme(&theme())
        .with_prompt(prompt)
        .default(default)
        .interact_opt()
    {
        Ok(Some(true)) => Answer::Yes,
        // An escape, or a terminal that broke mid-question: not consent.
        Ok(Some(false)) | Ok(None) => Answer::No,
        Err(err) => unanswered(what, err).unwrap_or(Answer::NobodyToAsk),
    }
}

/// Reads a secret typed at the terminal, or piped in.
///
/// On a terminal this prompts and reads without echoing, so a pasted value does
/// not stay in the scrollback. Otherwise it reads stdin to the end, so the value
/// can be piped — `console` returns an empty string for a non-terminal rather
/// than reading stdin, so that case is handled here.
///
/// The input comes back as typed; callers decide what trimming is safe for the
/// kind of secret they asked for. The prompt goes to stderr, leaving stdout as
/// whatever the command actually produces.
pub fn read_secret(prompt: &str) -> io::Result<String> {
    // Gate on *stdin*, because that is where the secret comes from. Asking
    // whether stderr is a terminal would get this wrong for the common
    // `echo "$KEY" | encore ...` shape, where stdin is a pipe but stderr is
    // still the terminal — and `console` would then read from `/dev/tty`,
    // prompting the user and ignoring the piped value entirely.
    if !std::io::stdin().is_terminal() {
        let mut input = String::new();
        io::stdin().read_to_string(&mut input)?;
        return Ok(input);
    }

    let term = Term::stderr();
    term.write_str(prompt)?;
    // `read_secure_line` writes the newline the unechoed Return did not, and
    // trims it from what it returns.
    term.read_secure_line()
}

/// A one-line "still working" indicator for a wait with no progress to report.
///
/// Draws on stderr, so it never contaminates captured stdout, and only when
/// stderr is a terminal — in a pipe or a CI log an animation is just noise.
pub struct Spinner {
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Spinner {
    /// Starts a spinner, or prints `message` once if this is not a terminal.
    ///
    /// Must be called from inside a tokio runtime.
    pub fn start(message: impl Into<String>) -> Self {
        let message = message.into();
        let term = Term::stderr();
        if !term.is_term() {
            let _ = term.write_line(&format!("{message}..."));
            return Self { task: None };
        }

        let task = tokio::spawn(async move {
            // Braille frames at 100ms, as the Go CLI used.
            const FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let term = Term::stderr();
            let _ = term.hide_cursor();
            for frame in FRAMES.iter().cycle() {
                // Rewriting the same line, so clear it rather than appending.
                let _ = term.clear_line();
                let _ = term.write_str(&format!("{frame} {message}"));
                let _ = term.flush();
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        Self { task: Some(task) }
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        let Some(task) = self.task.take() else {
            return;
        };
        task.abort();
        // Leave the line clean for whatever prints next, and never leave the
        // cursor hidden — that outlives the process and looks like a broken
        // terminal.
        let term = Term::stderr();
        let _ = term.clear_line();
        let _ = term.show_cursor();
        let _ = term.flush();
    }
}
