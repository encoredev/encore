//! Adapter from the daemon's `BuildMessage` wire stream to the Build TUI's
//! [`BuildEvent`] model (mirrors [`crate::run_ui`]).
//!
//! The TUI crate (`encore_build_tui`) is decoupled from the wire: it consumes a
//! channel of [`BuildEvent`]s and reports [`TuiCommand`](encore_build_tui::TuiCommand)s
//! back. Both renderers share one reader and one build outcome.

use anyhow::Context;
use encore_build_tui::event as ev;
use encore_build_tui::{BuildEvent, TuiCommand};
use tokio::sync::mpsc;

use crate::daemon::pb::{BuildMessage, build_message};
use crate::term::status::ProgramStatus;

/// Listen for Ctrl-C while connecting and waiting for the Build response
/// headers. Once the TUI starts, it handles interrupts as quit requests.
pub async fn run<F: AsyncFnMut() -> Option<BuildMessage>>(
    setup: impl Future<Output = anyhow::Result<F>>,
    interrupt: impl Future<Output = std::io::Result<()>> + Send,
    use_tui: bool,
    status: &mut ProgramStatus<impl std::io::Write>,
) -> anyhow::Result<i32> {
    let mut interrupt = Box::pin(interrupt);
    let next = tokio::select! {
        biased;
        _ = &mut interrupt => {
            status.idle("Build cancelled");
            return Ok(130);
        }
        result = async {
            let result = setup.await;
            // Cold startup waits synchronously under daemon.lock. Yield so
            // a queued interrupt takes priority even if that wait timed out.
            tokio::task::yield_now().await;
            result
        } => result?,
    };
    let (events, rx) = mpsc::channel(256);
    let (commands, cmd_rx) = mpsc::unbounded_channel();
    let reader = forward(next, events, cmd_rx, status);
    let render = async move {
        if use_tui {
            encore_build_tui::run_with_interrupt(rx, commands, interrupt)
                .await
                .context("build TUI")
        } else {
            tokio::select! {
                code = encore_build_tui::run_plain(rx) => {
                    // The plain renderer returns after draining the queue. The
                    // reader only waits for this acknowledgement if it sent Exit.
                    let _ = commands.send(TuiCommand::Finished(code));
                    Ok(code)
                }
                _ = interrupt => {
                    let _ = commands.send(TuiCommand::Stop);
                    Ok(130)
                }
            }
        }
    };
    // Observe even a final Stop before returning and dropping the stream.
    let ((), result) = tokio::join!(reader, render);
    result
}

/// An Exit queued behind output is still cancellable. Only the renderer
/// knows whether it accepted that result or the user stopped the build first.
async fn forward(
    mut next: impl AsyncFnMut() -> Option<BuildMessage>,
    events: mpsc::Sender<BuildEvent>,
    mut commands: mpsc::UnboundedReceiver<TuiCommand>,
    status: &mut ProgramStatus<impl std::io::Write>,
) {
    let send = async move {
        while let Some(msg) = next().await {
            let Some(event) = to_event(msg) else { continue };
            let is_exit = matches!(event, BuildEvent::Exit(_));
            if events.send(event).await.is_err() {
                break;
            }
            if is_exit {
                return true;
            }
        }
        false
    };
    // Stop must also interrupt a blocked send to a full queue.
    let command = tokio::select! {
        biased;
        command = commands.recv() => command,
        sent_exit = send => if sent_exit { commands.recv().await } else { None },
    };
    match command {
        Some(TuiCommand::Finished(0)) => status.done("Build succeeded"),
        Some(TuiCommand::Finished(_)) => status.error("Build failed"),
        Some(TuiCommand::Stop) => status.idle("Build cancelled"),
        Some(TuiCommand::ForceQuit) | None => status.error("Build result unavailable"),
    }
}

/// Translates one wire message into a TUI event. Returns `None` for the
/// reports of images built (the services' own states already say so) and for
/// the unspecified/empty message.
pub fn to_event(msg: BuildMessage) -> Option<BuildEvent> {
    // Every message carries the daemon's emit time; the log-bearing events keep
    // it (formatted as a UTC time-of-day) so either renderer can prefix its lines
    // with a timestamp.
    let ts = fmt_time(msg.ts);
    Some(match msg.msg? {
        build_message::Msg::Started(s) => BuildEvent::Started(ev::BuildInfo {
            app: s.app,
            target: target_kind(s.target),
            service_count: s.service_count,
        }),
        build_message::Msg::ServiceState(s) => BuildEvent::ServiceState(ev::ServiceUpdate {
            service: s.service,
            state: build_state(s.status),
            detail: s.detail,
        }),
        build_message::Msg::Output(o) => {
            // The proto carries raw bytes (stdout xor stderr) tagged with the
            // service. Decode lossily and hand the TUI a trimmed line.
            let (bytes, is_stderr) = if o.stderr.is_empty() {
                (o.stdout, false)
            } else {
                (o.stderr, true)
            };
            let line = String::from_utf8_lossy(&bytes).trim_end().to_string();
            BuildEvent::Output(ev::OutputChunk {
                service: o.service,
                line,
                is_stderr,
                ts,
            })
        }
        build_message::Msg::Diagnostic(d) => BuildEvent::Diagnostic(ev::Diagnostic {
            severity: if d.warning {
                ev::Severity::Warning
            } else {
                ev::Severity::Error
            },
            summary: d.summary,
            rendered: d.rendered,
            fatal: d.fatal,
        }),
        build_message::Msg::Exit(e) => BuildEvent::Exit(e.code),
        // For deployers reading the stream; the daemon also says where it
        // wrote the manifest, as output.
        build_message::Msg::Image(_) => return None,
    })
}

/// Formats a build message's emit timestamp as `HH:MM:SS.mmm` (UTC) for the log
/// prefix, or the empty string when a message carries no timestamp.
fn fmt_time(ts: Option<prost_types::Timestamp>) -> String {
    let Some(ts) = ts else {
        return String::new();
    };
    let secs = ts.seconds.rem_euclid(86_400) as u64;
    let millis = (ts.nanos / 1_000_000).clamp(0, 999) as u64;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60,
        millis
    )
}

fn target_kind(v: i32) -> ev::TargetKind {
    use crate::daemon::pb::BuildTargetKind as T;
    match T::try_from(v).unwrap_or(T::Unspecified) {
        T::Dist | T::Unspecified => ev::TargetKind::Dist,
        T::Oci => ev::TargetKind::Oci,
        T::Docker => ev::TargetKind::Docker,
    }
}

fn build_state(v: i32) -> ev::BuildState {
    use crate::daemon::pb::BuildStatus as S;
    match S::try_from(v).unwrap_or(S::Unspecified) {
        S::Pending | S::Unspecified => ev::BuildState::Pending,
        S::Building => ev::BuildState::Building,
        S::Packaging => ev::BuildState::Packaging,
        S::Done => ev::BuildState::Done,
        S::Failed => ev::BuildState::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pb::{
        BuildExit, BuildOutput, BuildServiceState, BuildStarted, BuildStatus, BuildTargetKind,
    };

    fn assert_outcome(bytes: &[u8], state: &str) {
        let output = std::str::from_utf8(bytes).unwrap();
        assert!(output.starts_with("\x1b]7501;state=working:"));
        assert!(output.contains(&format!("\x1b]7501;state={state}:")));
        assert_eq!(output.matches("\x1b]7501;").count(), 2);
    }

    fn exit(code: i32) -> BuildMessage {
        BuildMessage {
            msg: Some(build_message::Msg::Exit(BuildExit { code })),
            ts: None,
        }
    }

    #[tokio::test]
    async fn result_is_visible_before_q_and_not_replaced_on_dismissal() {
        for (code, state) in [(0, "done"), (1, "error"), (130, "error")] {
            let mut bytes = Vec::new();
            let mut status = ProgramStatus::start_on(Some(&mut bytes), "Building");
            let (events, mut rx) = mpsc::channel(1);
            let (commands, cmd_rx) = mpsc::unbounded_channel();
            let mut msg = Some(exit(code));
            let reader = forward(async || msg.take(), events, cmd_rx, &mut status);
            let accept = async {
                assert!(matches!(rx.recv().await, Some(BuildEvent::Exit(c)) if c == code));
                commands.send(TuiCommand::Finished(code)).unwrap();
            };
            tokio::join!(reader, accept);
            assert_outcome(&bytes, state);
            assert!(commands.send(TuiCommand::ForceQuit).is_err());
        }
    }

    #[tokio::test]
    async fn stop_before_the_renderer_consumes_a_queued_exit_cancels() {
        let mut bytes = Vec::new();
        let mut status = ProgramStatus::start_on(Some(&mut bytes), "Building");
        let (events, rx) = mpsc::channel(256);
        let (commands, cmd_rx) = mpsc::unbounded_channel();
        let output = to_event(BuildMessage {
            msg: Some(build_message::Msg::Output(BuildOutput::default())),
            ts: None,
        })
        .unwrap();
        for _ in 0..240 {
            events.try_send(output.clone()).unwrap();
        }
        let mut msg = Some(exit(0));
        let reader = forward(async || msg.take(), events, cmd_rx, &mut status);
        let cancel = async {
            assert_eq!(rx.len(), 241, "Exit must be queued but not consumed");
            commands.send(TuiCommand::Stop).unwrap();
        };
        tokio::join!(biased; reader, cancel);
        assert_outcome(&bytes, "idle");
    }

    #[tokio::test]
    async fn stop_wins_over_pending_exit_even_if_renderer_already_returned() {
        let mut bytes = Vec::new();
        let mut status = ProgramStatus::start_on(Some(&mut bytes), "Building");
        let (events, rx) = mpsc::channel(1);
        let (commands, cmd_rx) = mpsc::unbounded_channel();
        commands.send(TuiCommand::Stop).unwrap();
        drop(commands);
        drop(rx);
        forward(async || Some(exit(0)), events, cmd_rx, &mut status).await;
        assert_outcome(&bytes, "idle");
    }

    #[tokio::test]
    async fn interrupt_during_setup_wins_even_when_startup_times_out_in_the_same_poll() {
        for (use_tui, timeout) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut bytes = Vec::new();
            let mut status = ProgramStatus::start_on(Some(&mut bytes), "Building");
            let (started, interrupt) = tokio::sync::oneshot::channel();
            let setup = async {
                started.send(()).unwrap();
                if timeout {
                    anyhow::bail!("timed out waiting for daemon to start");
                }
                std::future::pending::<()>().await;
                Ok(async || None)
            };
            let signal = async {
                interrupt.await.unwrap();
                Ok(())
            };
            assert_eq!(run(setup, signal, use_tui, &mut status).await.unwrap(), 130);
            assert_outcome(&bytes, "idle");
        }
    }

    #[tokio::test]
    async fn plain_stream_end_preserves_exit_code_but_never_implies_success() {
        for (code, state) in [(None, "error"), (Some(0), "done"), (Some(3), "error")] {
            let mut bytes = Vec::new();
            let mut status = ProgramStatus::start_on(Some(&mut bytes), "Building");
            let mut msg = code.map(exit);
            let setup = async { Ok(async move || msg.take()) };
            let result = run(setup, std::future::pending(), false, &mut status)
                .await
                .unwrap();
            assert_eq!(result, code.unwrap_or(0));
            assert_outcome(&bytes, state);
        }
    }

    #[test]
    fn maps_started() {
        let msg = BuildMessage {
            msg: Some(build_message::Msg::Started(BuildStarted {
                app: "myapp".into(),
                target: BuildTargetKind::Docker as i32,
                service_count: 3,
            })),
            ts: None,
        };
        match to_event(msg).unwrap() {
            BuildEvent::Started(i) => {
                assert_eq!(i.app, "myapp");
                assert_eq!(i.target, ev::TargetKind::Docker);
                assert_eq!(i.service_count, 3);
            }
            other => panic!("expected Started, got {other:?}"),
        }
    }

    #[test]
    fn maps_service_state() {
        let msg = BuildMessage {
            msg: Some(build_message::Msg::ServiceState(BuildServiceState {
                service: "users".into(),
                status: BuildStatus::Building as i32,
                detail: None,
            })),
            ts: None,
        };
        match to_event(msg).unwrap() {
            BuildEvent::ServiceState(u) => {
                assert_eq!(u.service, "users");
                assert_eq!(u.state, ev::BuildState::Building);
            }
            other => panic!("expected ServiceState, got {other:?}"),
        }
    }

    #[test]
    fn maps_tagged_stderr_output() {
        let msg = BuildMessage {
            msg: Some(build_message::Msg::Output(BuildOutput {
                stdout: Vec::new(),
                stderr: b"boom\n".to_vec(),
                service: "email".into(),
            })),
            // 01:02:03.400 UTC.
            ts: Some(prost_types::Timestamp {
                seconds: 3723,
                nanos: 400_000_000,
            }),
        };
        match to_event(msg).unwrap() {
            BuildEvent::Output(o) => {
                assert_eq!(o.service, "email");
                assert!(o.is_stderr);
                assert_eq!(o.line, "boom");
                assert_eq!(o.ts, "01:02:03.400");
            }
            other => panic!("expected Output, got {other:?}"),
        }
    }

    #[test]
    fn maps_exit() {
        assert!(matches!(to_event(exit(3)), Some(BuildEvent::Exit(3))));
    }

    #[test]
    fn unstamped_message_formats_to_empty() {
        assert_eq!(fmt_time(None), "");
    }
}
