//! A synthetic build that drives the Build TUI without a daemon.
//!
//! Run it with `cargo run -p encore-build-tui --example demo`. It fabricates a
//! handful of services that build (with per-service output), packages, and one
//! that fails — so the UI, the collapse/expand, and the failure auto-expand can
//! be seen and iterated on in isolation.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::sleep;

use encore_build_tui::event::*;

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let (ev_tx, ev_rx) = mpsc::channel::<BuildEvent>(256);
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<TuiCommand>();

    let feeder = tokio::spawn(feed(ev_tx));
    // The demo has no real build to cancel; just drain the commands.
    let cmd_task = tokio::spawn(async move { while cmd_rx.recv().await.is_some() {} });

    let code = encore_build_tui::run(ev_rx, cmd_tx).await?;
    feeder.abort();
    cmd_task.abort();
    std::process::exit(code);
}

async fn feed(tx: mpsc::Sender<BuildEvent>) {
    let services = ["users", "orders", "billing", "email"];
    let _ = tx
        .send(BuildEvent::Started(BuildInfo {
            app: "myapp".into(),
            target: TargetKind::Docker,
            service_count: services.len() as u32,
        }))
        .await;
    for s in services {
        let _ = tx.send(state(s, BuildState::Pending)).await;
    }
    let _ = tx
        .send(build_line(
            "==> building 4 service(s) (up to 4 in parallel)",
        ))
        .await;

    for s in services {
        let _ = tx.send(state(s, BuildState::Building)).await;
        for step in [
            "bundling with rolldown",
            "assembling node_modules",
            "bundled 42 dependenc(ies)",
        ] {
            sleep(Duration::from_millis(450)).await;
            let _ = tx.send(out(s, step)).await;
        }

        // Fail one service to show the failure auto-expand + Problems path.
        if s == "email" {
            let _ = tx
                .send(err(s, "error: TS2304: cannot find name 'Foo'"))
                .await;
            let _ = tx
                .send(BuildEvent::ServiceState(ServiceUpdate {
                    service: s.into(),
                    state: BuildState::Failed,
                    detail: Some("build command exited with code 2".into()),
                }))
                .await;
            continue;
        }

        let _ = tx.send(state(s, BuildState::Packaging)).await;
        sleep(Duration::from_millis(450)).await;
        let _ = tx
            .send(out(
                s,
                &format!("loading image myapp/{s}:latest into Docker"),
            ))
            .await;
        let _ = tx.send(out(s, "image ready")).await;
        let _ = tx.send(state(s, BuildState::Done)).await;
    }

    let _ = tx.send(build_line("==> build failed")).await;
    let _ = tx.send(BuildEvent::Exit(1)).await;
}

fn state(s: &str, st: BuildState) -> BuildEvent {
    BuildEvent::ServiceState(ServiceUpdate {
        service: s.into(),
        state: st,
        detail: None,
    })
}

fn out(s: &str, line: &str) -> BuildEvent {
    BuildEvent::Output(OutputChunk {
        service: s.into(),
        line: line.into(),
        is_stderr: false,
        ts: now_hms(),
    })
}

fn err(s: &str, line: &str) -> BuildEvent {
    BuildEvent::Output(OutputChunk {
        service: s.into(),
        line: line.into(),
        is_stderr: true,
        ts: now_hms(),
    })
}

fn build_line(line: &str) -> BuildEvent {
    BuildEvent::Output(OutputChunk {
        service: String::new(),
        line: line.into(),
        is_stderr: false,
        ts: now_hms(),
    })
}

/// The current wall-clock time as `HH:MM:SS.mmm` (UTC), matching how the daemon
/// stamps real build output — so the demo exercises the timestamp column too.
fn now_hms() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        (secs / 3600) % 24,
        (secs / 60) % 60,
        secs % 60,
        now.subsec_millis()
    )
}
