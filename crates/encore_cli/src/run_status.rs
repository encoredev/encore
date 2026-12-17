//! Terminal status for a foreground run. Both renderers read through the same
//! observer; only the command knows how the attachment ended.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::daemon::pb::{RunMessage, RunResourceKind, RunUnitState, run_message::Msg};
use crate::term::status::ProgramStatus;

// The TUI drains messages on a separate task, even while leaving the run.
type Shared<W> = Arc<Mutex<ProgramStatus<W>>>;

pub struct RunStatus<W = io::Stderr>(Option<Shared<W>>);

impl RunStatus {
    pub fn new(json: bool, background: bool) -> Self {
        Self((!json && !background).then(|| Arc::new(Mutex::new(ProgramStatus::for_terminal()))))
    }
}

impl<W: Write> RunStatus<W> {
    pub fn start(&self) {
        if let Some(status) = &self.0 {
            status.lock().unwrap().working("Starting run");
        }
    }

    pub fn follow(&self, stream: mpsc::Receiver<Result<RunMessage, String>>) -> Messages<W> {
        Messages {
            stream,
            status: self.0.clone().filter(|s| s.lock().unwrap().is_active()),
            watch: Watch::default(),
        }
    }

    /// An explicit daemon exit is distinct from a local interrupt (even
    /// code 130). A plain stream can also close without an exit record.
    pub fn ended(&mut self, code: Option<i32>) {
        if let Some(status) = self.0.take() {
            let mut status = status.lock().unwrap();
            match code {
                Some(0) => status.idle("Run ended"),
                Some(_) => status.error("Run failed"),
                None => status.error("Run stream lost"),
            }
        }
    }

    pub fn finish(self, result: &anyhow::Result<i32>) {
        if let Some(status) = self.0 {
            let mut status = status.lock().unwrap();
            match result {
                Ok(0 | 130) => status.idle("Left run"),
                _ => status.error("Run failed"),
            }
        }
    }
}

pub struct Messages<W> {
    stream: mpsc::Receiver<Result<RunMessage, String>>,
    status: Option<Shared<W>>,
    watch: Watch,
}

impl<W: Write> Messages<W> {
    pub async fn recv(&mut self) -> Option<Result<RunMessage, String>> {
        let Some(status) = &self.status else {
            return self.stream.recv().await;
        };
        let next = if let Some(deadline) = self.watch.settle_at {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => {
                    self.watch.settle_at = None;
                    self.watch.idle = true;
                    status.lock().unwrap().watching(if self.watch.has_problems() {
                        "Run has problems"
                    } else {
                        "Run attached"
                    });
                    self.stream.recv().await
                }
                next = self.stream.recv() => next,
            }
        } else {
            self.stream.recv().await
        };
        if let Some(Ok(RunMessage { msg: Some(msg), .. })) = &next
            && self.watch.observe(msg)
        {
            status.lock().unwrap().working("Updating app");
        }
        next
    }
}

// Gateways follows Started even for a gateway-less app, but precedes cold
// units and their starts. Reload ends *before* ChangeFollower asks to rebuild.
// Coalesce these bursts; neither cold nor affected units owe us a transition.
const SETTLE: Duration = Duration::from_millis(250);

type Unit = (bool, String); // frontend, name

#[derive(Default)]
struct Watch {
    idle: bool,
    gateways: bool,
    reloading: bool,
    reload_failed: bool,
    building: HashSet<Unit>,
    problems: HashMap<String, Unit>,
    settle_at: Option<Instant>,
}

impl Watch {
    fn has_problems(&self) -> bool {
        self.reload_failed || !self.problems.is_empty()
    }

    /// Returns whether work resumed. Logs, requests and samples must
    /// neither change the status nor postpone an idle report.
    fn observe(&mut self, msg: &Msg) -> bool {
        match msg {
            Msg::Gateways(_) => self.gateways = true,
            Msg::Reload(r) => {
                self.reloading = !r.ended;
                self.reload_failed = r.errors != 0;
            }
            Msg::ServiceState(s) => {
                let unit = (s.frontend, s.name.clone());
                if s.removed {
                    self.problems.retain(|_, owner| *owner != unit);
                }
                if !s.removed
                    && matches!(
                        s.state(),
                        RunUnitState::Building | RunUnitState::Starting | RunUnitState::Reloading
                    )
                {
                    self.building.insert(unit);
                } else {
                    self.building.remove(&unit);
                }
            }
            Msg::Problem(p) => {
                let frontend = p
                    .resource
                    .as_ref()
                    .is_some_and(|r| r.kind() == RunResourceKind::Frontend);
                self.problems
                    .insert(p.id.clone(), (frontend, p.unit.clone()));
            }
            Msg::ProblemResolved(p) => {
                self.problems.remove(&p.id);
            }
            _ => return false,
        }
        let busy = self.reloading || !self.building.is_empty();
        self.settle_at =
            (!busy && (self.gateways || self.has_problems())).then(|| Instant::now() + SETTLE);
        busy && std::mem::take(&mut self.idle)
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use tokio::time::timeout;

    use super::*;
    use crate::daemon::pb::{RunProblem, RunProblemResolved, RunReload, RunServiceState};

    const START: (&str, &str) = ("working", "Starting run");
    const UPDATE: (&str, &str) = ("working", "Updating app");
    const IDLE: (&str, &str) = ("idle", "Run attached");
    const PROBLEMS: (&str, &str) = ("idle", "Run has problems");

    fn status(bytes: &mut Vec<u8>) -> RunStatus<&mut Vec<u8>> {
        let program = ProgramStatus::start_on(Some(bytes), "Starting run");
        RunStatus(Some(Arc::new(Mutex::new(program))))
    }

    fn assert_reports(bytes: &[u8], reports: &[(&str, &str)]) {
        let expected: String = reports
            .iter()
            .map(|(state, message)| {
                let msg = STANDARD.encode(message);
                format!("\x1b]7501;state={state}:app=encore:msg={msg}\x1b\\")
            })
            .collect();
        assert_eq!(std::str::from_utf8(bytes).unwrap(), expected);
    }

    // A gap between batches lets a pending idle report fire, with no more
    // messages to wake the reader. A ticker can cancel recv in plain mode.
    async fn replay(batches: impl IntoIterator<Item = Vec<Msg>>, reports: &[(&str, &str)]) {
        let mut bytes = Vec::new();
        let (tx, rx) = mpsc::channel(1);
        let mut stream = status(&mut bytes).follow(rx);
        for batch in batches {
            for msg in batch {
                let message = RunMessage {
                    msg: Some(msg),
                    ..Default::default()
                };
                tx.send(Ok(message.clone())).await.unwrap();
                assert_eq!(stream.recv().await.unwrap().unwrap(), message);
            }
            for _ in 0..3 {
                assert!(timeout(SETTLE / 2, stream.recv()).await.is_err());
            }
        }
        drop(stream);
        assert_reports(&bytes, reports);
    }

    fn service(name: &str, state: RunUnitState) -> Msg {
        Msg::ServiceState(RunServiceState {
            name: name.into(),
            state: state as i32,
            ..Default::default()
        })
    }

    fn problem(id: &str) -> Msg {
        Msg::Problem(RunProblem {
            id: id.into(),
            detail: "private diagnostic".into(),
            ..Default::default()
        })
    }

    fn resolved(id: &str) -> Msg {
        Msg::ProblemResolved(RunProblemResolved { id: id.into() })
    }

    fn reload_end(errors: u32) -> Msg {
        Msg::Reload(RunReload {
            ended: true,
            errors,
            ..Default::default()
        })
    }

    #[tokio::test(start_paused = true)]
    async fn startup_waits_for_gateways_and_parallel_builds_but_not_cold_units() {
        use RunUnitState::*;
        let mut batches = vec![
            vec![Msg::Started(Default::default())],
            vec![
                Msg::Gateways(Default::default()),
                service("cold", Inactive),
                service("a", Building),
                service("b", Starting),
            ],
            vec![service("a", Active)],
        ];
        replay(batches.clone(), &[START]).await;
        batches.push(vec![service("b", Active)]);
        batches.push(vec![
            Msg::Stats(Default::default()),
            Msg::Log(Default::default()),
            Msg::RequestStarted(Default::default()),
            Msg::RequestEnded(Default::default()),
            Msg::Output(Default::default()),
        ]);
        replay(batches, &[START, IDLE]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn reload_then_rebuild_or_no_rebuild() {
        use RunUnitState::*;
        let changed = Msg::Reload(RunReload {
            ended: true,
            affected: vec!["a".into()],
            ..Default::default()
        });
        replay(
            [
                vec![
                    Msg::Started(Default::default()),
                    Msg::Gateways(Default::default()),
                ],
                vec![Msg::Reload(Default::default())],
                vec![changed.clone(), service("a", Building)],
                vec![service("a", Starting)],
                vec![service("a", Active)],
                // With --watch=false we need not get a single unit update.
                vec![Msg::Reload(Default::default()), changed],
            ],
            &[START, IDLE, UPDATE, IDLE, UPDATE, IDLE],
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn failed_replacement_keeps_serving_until_a_retry_clears_the_problem() {
        use RunUnitState::*;
        replay(
            [
                vec![
                    Msg::Started(Default::default()),
                    Msg::Gateways(Default::default()),
                    service("a", Active),
                ],
                vec![service("a", Building)],
                vec![
                    Msg::ServiceState(RunServiceState {
                        name: "a".into(),
                        state: Active as i32,
                        previous_build: true,
                        ..Default::default()
                    }),
                    problem("build/a"),
                ],
                vec![
                    service("a", Building),
                    service("a", Active),
                    resolved("build/a"),
                ],
            ],
            &[START, IDLE, UPDATE, PROBLEMS, UPDATE, IDLE],
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn deferred_start_and_recovery_before_serving() {
        replay(
            [
                vec![problem("parse")],
                vec![
                    Msg::Reload(Default::default()),
                    problem("parse"),
                    reload_end(1),
                ],
                vec![
                    Msg::Reload(Default::default()),
                    resolved("parse"),
                    reload_end(0),
                ],
                vec![
                    Msg::Started(Default::default()),
                    Msg::Gateways(Default::default()),
                ],
            ],
            &[START, PROBLEMS, UPDATE, PROBLEMS, UPDATE, IDLE],
        )
        .await;
    }

    #[tokio::test(start_paused = true)]
    async fn attachment_replays_problems_and_clears_only_the_removed_unit() {
        replay(
            [
                vec![
                    Msg::Started(Default::default()),
                    Msg::Gateways(Default::default()),
                    Msg::Problem(RunProblem {
                        id: "build/a".into(),
                        unit: "a".into(),
                        ..Default::default()
                    }),
                    problem("config"),
                    problem("config"),
                ],
                vec![
                    resolved("config"),
                    Msg::ServiceState(RunServiceState {
                        name: "a".into(),
                        frontend: true,
                        removed: true,
                        ..Default::default()
                    }),
                ],
                vec![Msg::ServiceState(RunServiceState {
                    name: "a".into(),
                    removed: true,
                    ..Default::default()
                })],
                vec![Msg::Reload(Default::default()), reload_end(1)],
                vec![Msg::Reload(Default::default()), reload_end(0)],
            ],
            &[START, PROBLEMS, IDLE, UPDATE, PROBLEMS, UPDATE, IDLE],
        )
        .await;
    }

    #[test]
    fn explicit_exits_and_lost_stream_finish_once() {
        for (code, report) in [
            (Some(0), ("idle", "Run ended")),
            (Some(1), ("error", "Run failed")),
            (Some(130), ("error", "Run failed")),
            (None, ("error", "Run stream lost")),
        ] {
            let mut bytes = Vec::new();
            let mut run = status(&mut bytes);
            run.ended(code);
            run.finish(&Ok(code.unwrap_or_default()));
            assert_reports(&bytes, &[START, report]);
        }
    }

    #[test]
    fn leaving_and_cancelling_are_not_fatal_but_setup_and_transport_errors_are() {
        for (result, report) in [
            (Ok(0), ("idle", "Left run")),
            (Ok(130), ("idle", "Left run")),
            (Err(anyhow::anyhow!("private")), ("error", "Run failed")),
        ] {
            let mut bytes = Vec::new();
            status(&mut bytes).finish(&result);
            assert_reports(&bytes, &[START, report]);
        }
    }

    #[test]
    fn json_and_detached_never_start_a_report() {
        assert!(RunStatus::new(true, false).0.is_none());
        assert!(RunStatus::new(false, true).0.is_none());
    }
}
