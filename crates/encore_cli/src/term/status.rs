//! OSC 7501 program status for interactive commands. Machine-output and
//! detached modes should not start a report, even when launched from a TTY.

use std::io::{self, IsTerminal, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// One command. Only the first explicit outcome is reported; dropping
/// the handle says nothing about whether the command succeeded.
pub struct ProgramStatus<W = io::Stderr> {
    output: Option<W>,
    last: Option<(&'static str, &'static str)>,
}

impl ProgramStatus {
    /// Choose the terminal before registering for interrupts. Announce work
    /// only once the command can handle a cancellation.
    pub fn for_terminal() -> Self {
        Self {
            output: Self::interactive_output().filter(|_| foreground()),
            last: None,
        }
    }

    pub fn start(message: &'static str) -> Self {
        Self::start_on(Self::interactive_output(), message)
    }

    pub(crate) fn interactive_output() -> Option<io::Stderr> {
        let enabled = interactive(
            io::stdin().is_terminal(),
            io::stdout().is_terminal(),
            io::stderr().is_terminal(),
            std::env::var("TERM").ok().as_deref(),
        );
        enabled.then(io::stderr)
    }
}

fn interactive(stdin: bool, stdout: bool, stderr: bool, term: Option<&str>) -> bool {
    stdin && stdout && stderr && term != Some("dumb")
}

#[cfg(unix)]
fn foreground_job(groups: [libc::pid_t; 3], ours: libc::pid_t) -> bool {
    // A PTY without job control has no foreground group to compare.
    groups.into_iter().all(|group| group <= 0 || group == ours)
}

impl<W: Write> ProgramStatus<W> {
    pub(crate) fn start_on(output: Option<W>, message: &'static str) -> Self {
        let mut status = Self { output, last: None };
        status.working(message);
        status
    }

    /// Whether the command needs to stay around to report its outcome.
    pub fn is_active(&self) -> bool {
        self.output.is_some()
    }

    pub fn working(&mut self, message: &'static str) {
        self.update("working", message);
    }

    pub fn blocked_auth(&mut self, message: &'static str) {
        self.update("blocked:kind=auth", message);
    }

    pub fn blocked_permission(&mut self, message: &'static str) {
        self.update("blocked:kind=permission", message);
    }

    fn update(&mut self, state: &'static str, message: &'static str) {
        if let Some(out) = &mut self.output
            && self.last != Some((state, message))
        {
            if report(out, state, message) {
                self.last = Some((state, message));
            } else if self.last.is_none() {
                // A suppressed start suppresses the rest of the command too.
                self.output = None;
            }
        }
    }

    pub fn done(&mut self, message: &'static str) {
        self.finish("done", message);
    }

    pub fn error(&mut self, message: &'static str) {
        self.finish("error", message);
    }

    /// Idle between builds, without ending the watcher.
    pub fn watching(&mut self, message: &'static str) {
        self.update("idle", message);
    }

    pub fn idle(&mut self, message: &'static str) {
        self.finish("idle", message);
    }

    fn finish(&mut self, state: &str, message: &'static str) {
        if let Some(mut out) = self.output.take()
            && self.last.is_some()
        {
            report(&mut out, state, message);
        }
    }
}

fn foreground() -> bool {
    #[cfg(unix)]
    return foreground_job(
        [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO]
            .map(|fd| unsafe { libc::tcgetpgrp(fd) }),
        unsafe { libc::getpgrp() },
    );
    #[cfg(not(unix))]
    true
}

fn report(out: &mut impl Write, state: &str, message: &'static str) -> bool {
    // A shell can resume a stopped job in the background between reports.
    if message.chars().any(char::is_control) || !foreground() {
        return false;
    }
    let app = crate::cli_name(&std::env::args_os().next().unwrap_or_default());
    let msg = STANDARD.encode(message);
    let record = format!("\x1b]7501;state={state}:app={app}:msg={msg}\x1b\\");
    out.write_all(record.as_bytes()).is_ok()
}

#[cfg(test)]
pub(crate) fn records(expected: &[(&str, &str)]) -> Vec<u8> {
    expected
        .iter()
        .map(|(state, message)| {
            let msg = STANDARD.encode(message);
            format!("\x1b]7501;state={state}:app=encore:msg={msg}\x1b\\")
        })
        .collect::<String>()
        .into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_all_three_terminals_and_skips_dumb() {
        let term = Some("xterm-256color");
        assert!(interactive(true, true, true, term));
        assert!(!interactive(false, true, true, term));
        assert!(!interactive(true, false, true, term));
        assert!(!interactive(true, true, false, term));
        assert!(!interactive(true, true, true, Some("dumb")));
    }

    #[cfg(unix)]
    #[test]
    fn separate_stderr_pty_does_not_hide_a_background_job() {
        assert!(!foreground_job([10, 10, -1], 20));
        assert!(!foreground_job([10, -1, -1], 20));
        assert!(!foreground_job([-1, -1, 10], 20));
        assert!(foreground_job([20, 20, -1], 20));
        assert!(foreground_job([-1, -1, -1], 20));
    }

    #[test]
    fn reports_utf8_with_standard_base64_and_only_one_result() {
        let mut bytes = Vec::new();
        let mut status = ProgramStatus::start_on(Some(&mut bytes), "Building");
        assert!(status.is_active());
        status.done("Build ✓");
        assert!(!status.is_active());
        status.error("Build failed");
        status.idle("Cancelled");
        assert_eq!(
            bytes,
            concat!(
                "\x1b]7501;state=working:app=encore:msg=QnVpbGRpbmc=\x1b\\",
                "\x1b]7501;state=done:app=encore:msg=QnVpbGQg4pyT\x1b\\",
            )
            .as_bytes()
        );
    }

    #[test]
    fn updates_only_on_change_and_never_after_an_outcome() {
        let mut bytes = Vec::new();
        let mut status = ProgramStatus::start_on(Some(&mut bytes), "Login");
        status.working("Login");
        status.blocked_auth("Approve");
        status.blocked_auth("Approve");
        status.working("Login");
        status.working("Saving");
        status.error("Failed");
        status.blocked_auth("Approve");
        status.working("Login");
        assert_eq!(
            bytes,
            concat!(
                "\x1b]7501;state=working:app=encore:msg=TG9naW4=\x1b\\",
                "\x1b]7501;state=blocked:kind=auth:app=encore:msg=QXBwcm92ZQ==\x1b\\",
                "\x1b]7501;state=working:app=encore:msg=TG9naW4=\x1b\\",
                "\x1b]7501;state=working:app=encore:msg=U2F2aW5n\x1b\\",
                "\x1b]7501;state=error:app=encore:msg=RmFpbGVk\x1b\\",
            )
            .as_bytes()
        );
    }

    #[test]
    fn a_suppressed_start_suppresses_the_result() {
        let mut bytes = Vec::new();
        let mut status = ProgramStatus::start_on(Some(&mut bytes), "bad\nmessage");
        assert!(!status.is_active());
        status.blocked_auth("Approve");
        status.working("Login");
        status.done("Build succeeded");
        assert!(bytes.is_empty());
    }

    #[test]
    fn rejects_controls_and_does_not_finish_on_drop() {
        let mut bytes = Vec::new();
        report(&mut bytes, "working", "bad\u{9b}message");
        assert!(bytes.is_empty());
        let _ = ProgramStatus::start_on(Some(&mut bytes), "Building");
        assert_eq!(
            bytes,
            b"\x1b]7501;state=working:app=encore:msg=QnVpbGRpbmc=\x1b\\"
        );
    }
}
