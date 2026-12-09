//! What happens to the processes: each lifecycle event is logged, and state
//! changes are passed on to the supervision loop as [`Notice`]s.
//!
//! The processes' output does not come this way: it goes to process log
//! files, which the log collector reads (see [`crate::log`]). The process
//! manager reports an exit once the process's output is in its file, and the
//! exit is logged once the collector has read the files to their end, so it
//! prints after the lines the process printed before it exited, waiting up
//! to [`SYNC_TIMEOUT`].

use std::time::Duration;

use encore_log_collector::Syncer;
use encore_procmgr::{ExitReason, ProcessExitedEvent, SupervisorEvent, UnitState};
use tokio::sync::mpsc;

/// How long an exit waits for the process's last lines.
pub const SYNC_TIMEOUT: Duration = Duration::from_secs(1);

/// What the supervision loop hears about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// A process's unit changed state.
    State { unit: String, state: UnitState },
}

/// Log `events` until the stream ends, passing state changes to `notices`.
/// `sync` orders an exit after the process's last lines.
pub async fn forward(
    mut events: mpsc::Receiver<SupervisorEvent>,
    notices: mpsc::UnboundedSender<Notice>,
    sync: Syncer,
) {
    while let Some(event) = events.recv().await {
        match event {
            // A build step's output; a container's processes have none.
            SupervisorEvent::Output(_) => {}
            SupervisorEvent::UnitStateChanged(change) => {
                tracing::info!(
                    unit = %change.unit,
                    from = ?change.old,
                    to = ?change.new,
                    "state changed"
                );
                let _ = notices.send(Notice::State {
                    unit: change.unit.0,
                    state: change.new,
                });
            }
            SupervisorEvent::UnitReady(ready) => {
                tracing::info!(unit = %ready.unit, "ready");
            }
            SupervisorEvent::ProcessExited(exit) => {
                let _ = tokio::time::timeout(SYNC_TIMEOUT, sync.read()).await;
                log_exit(&exit);
            }
        }
    }
}

fn log_exit(exit: &ProcessExitedEvent) {
    match exit.reason {
        ExitReason::KilledByManager => {
            tracing::info!(unit = %exit.unit, code = ?exit.status, "stopped");
        }
        ExitReason::Exited if exit.status == Some(0) => {
            tracing::info!(unit = %exit.unit, "exited");
        }
        reason => {
            tracing::warn!(unit = %exit.unit, code = ?exit.status, ?reason, "exited");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    use encore_log_collector::{LogCollector, LogCollectorConfig};
    use encore_procmgr::{InstanceId, UnitName, UnitStateChanged};

    #[tokio::test]
    async fn state_changes_reach_the_supervision_loop() {
        let (tx, rx) = mpsc::channel(16);
        let (notices_tx, mut notices) = mpsc::unbounded_channel();
        tx.send(SupervisorEvent::UnitStateChanged(UnitStateChanged {
            seq: 1,
            unit: UnitName::new("users"),
            instance: InstanceId(1),
            generation: 0,
            old: UnitState::Active,
            new: UnitState::Failed,
            cause: None,
            exit: None,
            timestamp: SystemTime::now(),
        }))
        .await
        .unwrap();
        drop(tx);

        let dir = std::env::temp_dir().join(format!("lifecycle-{}", std::process::id()));
        let (collector, _) = LogCollector::spawn(LogCollectorConfig::new(&dir), Vec::new());
        forward(rx, notices_tx, collector.syncer()).await;
        assert_eq!(
            notices.recv().await,
            Some(Notice::State {
                unit: "users".into(),
                state: UnitState::Failed
            })
        );
        assert_eq!(notices.recv().await, None);
    }
}
