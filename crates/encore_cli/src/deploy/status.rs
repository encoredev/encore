//! Terminal status belongs to the CLI invocation, not the platform session or
//! the checks shared with MCP.

use std::io::Write;

use encore_platform::rollout::{Progress, Rollout};

use super::new::Format;
use super::{DeployCommands, DeployError};
use crate::term::status::ProgramStatus;

#[derive(Clone, Copy)]
enum Task {
    Check,
    New,
    Follow,
}

impl Task {
    fn for_command(cmd: &DeployCommands) -> Option<Self> {
        match cmd {
            DeployCommands::Check(args) if !args.wants_json() => Some(Self::Check),
            DeployCommands::New(args) if args.format == Format::Text => Some(Self::New),
            DeployCommands::Logs(args) if !args.json => Some(Self::Follow),
            DeployCommands::Wait(args) if args.format == Format::Text => Some(Self::Follow),
            _ => None,
        }
    }

    fn working(self) -> &'static str {
        match self {
            Self::Check => "Checking deployment readiness",
            Self::New => "Submitting deploy",
            Self::Follow => "Following deploy",
        }
    }

    fn finish(
        self,
        status: &mut ProgramStatus<impl Write>,
        result: &Result<i32, DeployError>,
        last: Option<Progress>,
    ) {
        // `new` only observes a rollout when it follows it. `logs` can
        // successfully show the logs of a failed rollout.
        match (self, result, last) {
            (Self::Check, Ok(0), _) => status.done("Deploy check passed"),
            (Self::Check, _, _) => status.error("Deploy check failed"),
            (Self::New, Ok(0), None) => status.done("Deploy submitted"),
            (Self::New, _, None) => status.error("Deploy submission failed"),
            (_, Ok(0), Some(Progress::Succeeded)) => status.done("Deploy succeeded"),
            (_, _, Some(Progress::Canceled)) => status.error("Deploy canceled"),
            (_, _, Some(Progress::Failed)) => status.error("Deploy failed"),
            (_, Err(DeployError::TimedOut { .. }), _) => status.error("Deploy wait timed out"),
            _ => status.error("Failed to follow deploy"),
        }
    }
}

/// The current snapshot is authoritative even when narration is off, or a
/// previous access request has already been announced.
fn progress(rollout: &Rollout) -> Progress {
    let progress = rollout.progress();
    if progress.is_finished() {
        return progress;
    }
    if rollout
        .stages()
        .any(|(_, stage)| stage.progress() == Progress::AwaitingApproval)
        || rollout.awaiting_jit.iter().any(|grant| {
            grant
                .approval_url
                .as_deref()
                .is_some_and(|url| !url.trim().is_empty())
        })
    {
        Progress::AwaitingApproval
    } else {
        progress
    }
}

pub(super) fn run(cmd: DeployCommands) -> Result<i32, DeployError> {
    if let Some(task) = Task::for_command(&cmd)
        && let Some(output) = ProgramStatus::interactive_output()
        && let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
    {
        return runtime
            .block_on(report(
                task,
                output,
                encore_os::signal::interrupt(),
                move |observe| super::execute(cmd, observe),
            ))
            .unwrap_or_else(|| interrupted());
    }
    super::execute(cmd, &|_| {})
}

/// Deploy commands are synchronous, including sleeps and potentially long log
/// reads. Keep the interrupt listener responsive while they run, and serialize
/// all reports on this thread.
async fn report(
    task: Task,
    output: impl Write,
    interrupt: impl Future<Output = std::io::Result<()>>,
    execute: impl FnOnce(&dyn Fn(&Rollout)) -> Result<i32, DeployError> + Send + 'static,
) -> Option<Result<i32, DeployError>> {
    let mut status = None;
    tokio::select! {
        biased;
        Ok(()) = interrupt => {},
        result = async {
            let status = status.insert(ProgramStatus::start_on(Some(output), task.working()));
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let worker = tokio::task::spawn_blocking(move || {
                execute(&|rollout| {
                    let _ = tx.send(progress(rollout));
                })
            });
            let mut last = None;
            while let Some(progress) = rx.recv().await {
                if progress == Progress::AwaitingApproval {
                    status.blocked_permission("Deploy awaiting approval");
                } else if !progress.is_finished() || last == Some(Progress::AwaitingApproval) {
                    // A finished rollout clears approval even while the command
                    // is still reading logs or fetching routes.
                    status.working(Task::Follow.working());
                }
                last = Some(progress);
            }
            let result = worker.await.unwrap_or_else(|err| Err(DeployError::Other(err.into())));
            task.finish(status, &result, last);
            result
        } => return Some(result),
    }
    if let Some(mut status) = status {
        status.idle("Deploy command interrupted");
    }
    None
}

fn interrupted() -> ! {
    // Interrupting the CLI does not cancel a remote rollout. Preserve the
    // signal exit without waiting for a blocked platform call to return.
    #[cfg(unix)]
    {
        // SAFETY: restore the default disposition before signalling ourselves.
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::raise(libc::SIGINT);
        }
        std::process::exit(130);
    }
    #[cfg(windows)]
    std::process::exit(0xc000013a_u32 as i32); // STATUS_CONTROL_C_EXIT
}

#[cfg(test)]
mod tests {
    use std::future::pending;
    use std::time::Duration;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use clap::Parser;
    use encore_platform::rollout::AwaitingGrant;
    use tokio::sync::watch;

    use super::*;
    use crate::deploy::follow::tests::{Scripted, rollout, stage};
    use crate::deploy::{logs, wait};
    use crate::report::Collected;

    fn command(args: &str) -> DeployCommands {
        let cli =
            crate::Cli::try_parse_from(format!("encore deploy {args}").split_whitespace()).unwrap();
        let crate::Commands::Deploy(cmd) = cli.command else {
            unreachable!()
        };
        cmd
    }

    fn records(expected: &[(&str, &str)]) -> Vec<u8> {
        expected
            .iter()
            .map(|(state, msg)| {
                format!(
                    "\x1b]7501;state={state}:app=encore:msg={}\x1b\\",
                    STANDARD.encode(msg)
                )
            })
            .collect::<String>()
            .into_bytes()
    }

    const FOLLOWING: (&str, &str) = ("working", "Following deploy");
    const APPROVAL: (&str, &str) = ("blocked:kind=permission", "Deploy awaiting approval");

    #[test]
    fn skips_list_and_all_json_forms() {
        for args in [
            "list",
            "check --json",
            "check --format json",
            "logs --json",
            "new --env prod --redeploy --format json",
            "wait --logs --format json",
        ] {
            assert!(Task::for_command(&command(args)).is_none(), "{args}");
        }
    }

    #[tokio::test]
    async fn new_distinguishes_submission_from_a_completed_deploy() {
        let args = "new --env prod --redeploy";
        let task = Task::for_command(&command(args)).unwrap();
        let submitting = ("working", "Submitting deploy");
        let succeeded = ("done", "Deploy succeeded");
        let running = rollout("running", "pending", &[]);
        let finished = rollout("completed", "success", &[]);
        for (snapshots, expected) in [
            (vec![], vec![submitting, ("done", "Deploy submitted")]),
            (vec![finished.clone()], vec![submitting, succeeded]),
            (
                vec![running, finished],
                vec![submitting, FOLLOWING, succeeded],
            ),
        ] {
            let mut bytes = vec![];
            report(task, &mut bytes, pending(), move |observe| {
                for snapshot in &snapshots {
                    observe(snapshot);
                }
                Ok(0)
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(bytes, records(&expected));
        }
    }

    #[tokio::test]
    async fn check_uses_the_exit_code_and_reports_early_errors() {
        let task = Task::for_command(&command("check")).unwrap();
        for (result, expected) in [
            (Ok(0), ("done", "Deploy check passed")),
            (Ok(1), ("error", "Deploy check failed")),
            (
                Err(DeployError::NotLinked),
                ("error", "Deploy check failed"),
            ),
        ] {
            let mut bytes = vec![];
            let _ = report(task, &mut bytes, pending(), move |_| result)
                .await
                .unwrap();
            assert_eq!(
                bytes,
                records(&[("working", "Checking deployment readiness"), expected])
            );
        }
    }

    async fn follow(
        args: &str,
        polls: Vec<Rollout>,
        expected: &[(&str, &str)],
    ) -> Result<i32, DeployError> {
        let cmd = command(args);
        let task = Task::for_command(&cmd).unwrap();
        let mut bytes = vec![];
        let result = report(task, &mut bytes, pending(), move |observe| {
            let cloud = Scripted::polling(polls);
            let mut out = Collected::default();
            match cmd {
                DeployCommands::Wait(args) => {
                    wait::execute("shop", Some("00tt"), &args, &cloud, &mut out, observe)?
                }
                DeployCommands::Logs(args) => {
                    logs::execute("shop", Some("00tt"), &args, &cloud, &mut out, observe)?
                }
                _ => unreachable!(),
            }
            Ok(0)
        })
        .await
        .unwrap();
        assert_eq!(bytes, records(expected));
        result
    }

    fn jit(url: Option<&str>) -> Rollout {
        Rollout {
            awaiting_jit: vec![AwaitingGrant {
                approval_url: url.map(str::to_owned),
            }],
            ..rollout("running", "pending", &[])
        }
    }

    #[tokio::test]
    async fn approvals_track_each_snapshot_even_without_narration() {
        let proposed = rollout(
            "running",
            "pending",
            &[
                stage("b", "completed", "success"),
                stage("i", "proposed", "unknown"),
            ],
        );
        let grant = jit(Some("https://example.test/secret"));
        let running = rollout("running", "pending", &[]);
        for args in ["wait", "logs"] {
            let polls = vec![
                proposed.clone(),
                proposed.clone(),
                running.clone(),
                grant.clone(),
                grant.clone(),
                jit(None),
                jit(Some(" ")),
                running.clone(),
                grant.clone(),
                running.clone(),
                rollout("completed", "success", &[]),
            ];
            follow(
                args,
                polls,
                &[
                    FOLLOWING,
                    APPROVAL,
                    FOLLOWING,
                    APPROVAL,
                    FOLLOWING,
                    APPROVAL,
                    FOLLOWING,
                    ("done", "Deploy succeeded"),
                ],
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn failed_and_canceled_rollouts_are_errors_but_logs_still_exits_zero() {
        for (conclusion, message) in [
            ("failure", "Deploy failed"),
            ("canceled", "Deploy canceled"),
        ] {
            let mut finished = rollout("completed", conclusion, &[]);
            finished.awaiting_jit = jit(Some("https://example.test/stale")).awaiting_jit;
            let expected = [FOLLOWING, ("error", message)];
            assert!(matches!(
                follow("wait", vec![finished.clone()], &expected).await,
                Err(DeployError::Unsuccessful { .. })
            ));
            assert_eq!(follow("logs", vec![finished], &expected).await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn timeout_does_not_claim_the_deploy_failed() {
        let result = follow(
            "wait --timeout 0s",
            vec![jit(Some("https://example.test/secret"))],
            &[FOLLOWING, APPROVAL, ("error", "Deploy wait timed out")],
        )
        .await;
        assert!(matches!(result, Err(DeployError::TimedOut { .. })));
    }

    // Synchronize with the bytes written, not the worker enqueueing a snapshot.
    struct Output(watch::Sender<Vec<u8>>);

    impl Write for Output {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.send_modify(|bytes| bytes.extend_from_slice(buf));
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    async fn expect_output(output: &mut watch::Receiver<Vec<u8>>, states: &[(&str, &str)]) {
        let expected = records(states);
        let actual = output
            .wait_for(|bytes| bytes.len() >= expected.len())
            .await
            .unwrap();
        assert_eq!(*actual, expected);
    }

    #[tokio::test]
    async fn terminal_snapshot_clears_approval_before_follow_up_finishes() {
        for (conclusion, outcome) in [
            ("success", ("done", "Deploy succeeded")),
            ("failure", ("error", "Deploy failed")),
        ] {
            let (tx, mut output) = watch::channel(vec![]);
            let (release, wait) = std::sync::mpsc::channel();
            let reporting = report(Task::Follow, Output(tx), pending(), move |observe| {
                observe(&jit(Some("https://example.test/secret")));
                observe(&rollout("completed", conclusion, &[]));
                // The command is still draining logs or fetching routes.
                wait.recv_timeout(Duration::from_secs(5)).unwrap();
                Ok(0)
            });
            let follow_up = async {
                expect_output(&mut output, &[FOLLOWING, APPROVAL, FOLLOWING]).await;
                release.send(()).unwrap();
            };
            let (result, ()) = tokio::join!(reporting, follow_up);
            result.unwrap().unwrap();
            assert_eq!(
                *output.borrow(),
                records(&[FOLLOWING, APPROVAL, FOLLOWING, outcome])
            );
        }
    }

    #[tokio::test]
    async fn interrupt_while_blocked_finishes_idle() {
        let (tx, mut output) = watch::channel(vec![]);
        let (stop, wait) = std::sync::mpsc::channel::<()>();
        let result = report(
            Task::Follow,
            Output(tx),
            async {
                expect_output(&mut output, &[FOLLOWING, APPROVAL]).await;
                Ok(())
            },
            move |observe| {
                observe(&jit(Some("https://example.test/secret")));
                let _ = wait.recv_timeout(Duration::from_secs(5));
                Ok(0)
            },
        )
        .await;
        drop(stop);
        assert!(result.is_none());
        assert_eq!(
            *output.borrow(),
            records(&[FOLLOWING, APPROVAL, ("idle", "Deploy command interrupted")])
        );
    }
}
