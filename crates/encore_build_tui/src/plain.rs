//! The plain renderer: the non-TTY / `--ui=plain` fallback.
//!
//! It consumes the very same [`BuildEvent`] stream the TUI does, printing output
//! and diagnostics line-by-line and ignoring the structured lifecycle events —
//! reproducing the pre-TUI behaviour with no second daemon code path. Output is
//! prefixed with its service (`name | line`), untagged build-level lines raw.

use tokio::sync::mpsc;

use crate::event::{BuildEvent, Severity};

/// Renders a build as plain lines until the stream ends, returning the exit code.
pub async fn run(mut events: mpsc::Receiver<BuildEvent>) -> i32 {
    let mut exit_code = 0;
    while let Some(ev) = events.recv().await {
        match ev {
            // Lifecycle and identity are implicit in the output on the plain path.
            BuildEvent::Started(_) | BuildEvent::ServiceState(_) => {}
            BuildEvent::Output(o) => {
                let tagged = if o.service.is_empty() {
                    o.line
                } else {
                    format!("{} | {}", o.service, o.line)
                };
                // Prefix the daemon's emit time when present (absent only for
                // unstamped sources like the demo).
                let text = if o.ts.is_empty() {
                    tagged
                } else {
                    format!("{} {}", o.ts, tagged)
                };
                if o.is_stderr {
                    eprintln!("{text}");
                } else {
                    println!("{text}");
                }
            }
            BuildEvent::Diagnostic(d) => {
                let tag = match d.severity {
                    Severity::Error => "error",
                    Severity::Warning => "warning",
                };
                eprintln!("{tag}: {}", d.summary);
                if !d.rendered.is_empty() {
                    eprintln!("{}", d.rendered);
                }
            }
            BuildEvent::Exit(code) => exit_code = code,
        }
    }
    exit_code
}
