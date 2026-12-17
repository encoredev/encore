//! OSC 7501 program status for interactive commands. Machine-output and
//! detached modes should not start a report, even when launched from a TTY.

use std::io::{self, IsTerminal, Write};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

/// One finite command. Only the first explicit outcome is reported; dropping
/// the handle says nothing about whether the command succeeded.
pub struct ProgramStatus<W = io::Stderr> {
    output: Option<W>,
}

impl ProgramStatus {
    pub fn start(message: &'static str) -> Self {
        let enabled = interactive(
            io::stdin().is_terminal(),
            io::stdout().is_terminal(),
            io::stderr().is_terminal(),
            std::env::var("TERM").ok().as_deref(),
        );
        Self::start_on(enabled.then(io::stderr), message)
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
    pub(crate) fn start_on(mut output: Option<W>, message: &'static str) -> Self {
        // A job brought to the foreground later must not report a result
        // without having reported its start.
        if let Some(out) = &mut output
            && !report(out, "working", message)
        {
            output = None;
        }
        Self { output }
    }

    pub fn done(&mut self, message: &'static str) {
        self.finish("done", message);
    }

    pub fn error(&mut self, message: &'static str) {
        self.finish("error", message);
    }

    pub fn idle(&mut self, message: &'static str) {
        self.finish("idle", message);
    }

    fn finish(&mut self, state: &str, message: &'static str) {
        if let Some(mut out) = self.output.take() {
            report(&mut out, state, message);
        }
    }
}

fn report(out: &mut impl Write, state: &str, message: &'static str) -> bool {
    if message.chars().any(char::is_control) {
        return false;
    }
    // A shell can resume a stopped job in the background between reports.
    // Its controlling terminal need not be the one receiving stderr.
    #[cfg(unix)]
    if !foreground_job(
        [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO]
            .map(|fd| unsafe { libc::tcgetpgrp(fd) }),
        unsafe { libc::getpgrp() },
    ) {
        return false;
    }
    let app = crate::cli_name(&std::env::args_os().next().unwrap_or_default());
    let msg = STANDARD.encode(message);
    let record = format!("\x1b]7501;state={state}:app={app}:msg={msg}\x1b\\");
    out.write_all(record.as_bytes()).is_ok()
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
        status.done("Build ✓");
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
    fn a_suppressed_start_suppresses_the_result() {
        let mut bytes = Vec::new();
        let mut status = ProgramStatus::start_on(Some(&mut bytes), "bad\nmessage");
        status.done("Build succeeded");
        assert!(bytes.is_empty());
    }

    #[test]
    fn rejects_controls_and_does_not_finish_on_drop() {
        let mut bytes = Vec::new();
        report(&mut bytes, "working", "bad\nmessage");
        report(&mut bytes, "working", "bad\u{9b}message");
        assert!(bytes.is_empty());
        let _ = ProgramStatus::start_on(Some(&mut bytes), "Building");
        assert_eq!(
            bytes,
            b"\x1b]7501;state=working:app=encore:msg=QnVpbGRpbmc=\x1b\\"
        );
    }
}
