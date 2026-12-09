//! Per-process supervision.
//!
//! Every running main process gets its own task ([`run_process_task`]). That
//! task is deliberately dumb: it waits for the child, accepts terminate/kill
//! requests over a control channel, and reports the exit. It owns *no* policy —
//! restarts, ordering, and reconciliation all live in the manager actor. This
//! separation is the whole point: the manager never holds a raw [`Child`], and
//! a process task never decides whether to restart.
//!
//! Two ways a process can end:
//! - **Unsolicited** — the child exits on its own. The task sends
//!   [`ManagerCommand::ProcessExited`] so the manager can apply its restart
//!   policy, once the child's pipes have ended and their output is in its
//!   process log file, waiting up to [`EXIT_OUTPUT_TIMEOUT`].
//! - **Manager-initiated** — the manager sends [`ProcessCommand::Terminate`] or
//!   [`ProcessCommand::Kill`]. The task signals the child, waits, and replies on
//!   the supplied oneshot. It does *not* send `ProcessExited`, so a stop never
//!   races with the manager's own bookkeeping.

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use bytes::BytesMut;
use encore_log_files::Stream;
use encore_os::process::SupervisedChild as Child;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};

use crate::error::ManagerError;
use crate::events::{EventSink, OutputEvent, OutputStream, SupervisorEvent, WeakEventSink};
use crate::executor::{BoxFuture, ExecError, Running, StartContext, UnitExecutor};
use crate::manager::ManagerCommand;
use crate::process_logs::{LogFiles, Output};
use crate::state::{ExitInfo, ExitReason, InstanceId};
use crate::unit::{CommandSpec, ExecStopPost, Unit, UnitName};

/// Reserved for the launcher; read by the SDK's resource setup.
pub const SERVICE_INSTANCE_ID_ENV: &str = "ENCORE_SERVICE_INSTANCE_ID";

/// How long an unsolicited exit waits for the process's output to be written
/// before it is reported.
const EXIT_OUTPUT_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a process whose handle was dropped is given to exit on `SIGTERM`
/// before it is killed.
const ORPHAN_GRACE: Duration = Duration::from_secs(3);

/// Read buffer size for a process output pipe, matching the daemon's pump.
const OUTPUT_CHUNK: usize = 8192;

/// A control request sent to a running process's supervision task. Each carries
/// a oneshot the task replies on once the process has actually exited.
pub enum ProcessCommand {
    /// Stop gracefully: `SIGTERM`, wait up to `grace`, then escalate to
    /// `SIGKILL`. On Windows this immediately kills the job and its descendants.
    Terminate {
        grace: Duration,
        done: oneshot::Sender<ExitInfo>,
    },
    /// Stop forcefully and immediately (`SIGKILL`).
    Kill { done: oneshot::Sender<ExitInfo> },
}

/// The manager's handle to a running process. Stored in
/// [`crate::state::UnitRuntime::process`]; dropping it does not stop the
/// process (the task keeps running), so the manager always terminates
/// explicitly.
pub struct ProcessHandle {
    /// The OS process id, if the spawn reported one.
    pub pid: Option<u32>,
    /// A unique, monotonically increasing id for this spawn. Used to discard
    /// stale exit reports from a process that has already been superseded.
    pub incarnation: u64,
    control: mpsc::Sender<ProcessCommand>,
}

impl ProcessHandle {
    /// Ask the process to stop gracefully, escalating to a kill after `grace`.
    /// Returns a receiver that resolves once it has exited, or `None` if the
    /// supervision task has already gone (the process is already dead).
    #[must_use]
    pub fn terminate(&self, grace: Duration) -> Option<oneshot::Receiver<ExitInfo>> {
        let (done, rx) = oneshot::channel();
        match self
            .control
            .try_send(ProcessCommand::Terminate { grace, done })
        {
            Ok(()) => Some(rx),
            Err(_) => None,
        }
    }

    /// Ask the process to stop forcefully. See [`terminate`](Self::terminate).
    #[must_use]
    pub fn kill(&self) -> Option<oneshot::Receiver<ExitInfo>> {
        let (done, rx) = oneshot::channel();
        match self.control.try_send(ProcessCommand::Kill { done }) {
            Ok(()) => Some(rx),
            Err(_) => None,
        }
    }
}

/// Run a short-lived lifecycle command (`ExecStartPre`/`ExecStartPost`/
/// `ExecStop`/`ExecReload`) to completion. A non-zero exit aborts the operation
/// unless the command opted into [`CommandSpec::ignore_failure`].
///
/// Its output goes to the unit's process log file, like the main process's.
pub(crate) async fn run_oneshot_command(
    unit: &Unit,
    spec: &CommandSpec,
    process_logs: &LogFiles,
    log_name: &UnitName,
) -> Result<(), ManagerError> {
    run_oneshot_command_within(unit, spec, process_logs, log_name, None).await
}

/// [`run_oneshot_command`], killing the command's process tree if it runs
/// longer than `timeout`, which fails it.
pub(crate) async fn run_oneshot_command_within(
    unit: &Unit,
    spec: &CommandSpec,
    process_logs: &LogFiles,
    log_name: &UnitName,
    timeout: Option<Duration>,
) -> Result<(), ManagerError> {
    let mut cmd = build_command(unit, spec);
    let service_instance_id = assign_launch_id(&mut cmd);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child =
        encore_os::process::spawn_supervised(cmd).map_err(|source| ManagerError::Spawn {
            unit: unit.name.clone(),
            program: spec.program.clone(),
            source,
        })?;
    pump_to_log_file(&mut child, process_logs, log_name, &service_instance_id);
    let waited = match timeout {
        Some(timeout) => tokio::time::timeout(timeout, child.wait()).await,
        None => Ok(child.wait().await),
    };
    let status = match waited {
        Ok(status) => status,
        Err(_) => {
            let _ = child.kill_tree();
            let _ = child.wait().await;
            return Err(ManagerError::CommandTimedOut {
                unit: unit.name.clone(),
                program: spec.program.clone(),
                timeout: timeout.unwrap_or_default(),
            });
        }
    };
    let status = status.map_err(|source| ManagerError::Spawn {
        unit: unit.name.clone(),
        program: spec.program.clone(),
        source,
    })?;

    if !status.success() && !spec.ignore_failure {
        return Err(ManagerError::CommandFailed {
            unit: unit.name.clone(),
            program: spec.program.clone(),
            code: status.code().unwrap_or(-1),
        });
    }
    Ok(())
}

/// What a process's supervision runs once the process has exited: its unit's
/// [`ExecStopPost`].
struct StopPost {
    /// The definition the process was started from, whose environment and
    /// working directory the commands run in.
    unit: Unit,
    logs: Arc<LogFiles>,
    log_name: UnitName,
}

impl StopPost {
    /// Runs the commands, telling them `exit_code` (empty when the manager
    /// ended the process or a signal did). Best-effort: a failure is logged.
    async fn run(&self, exit_code: &str) {
        let ExecStopPost {
            commands,
            exit_code_env,
            timeout,
        } = &self.unit.exec_stop_post;
        for command in commands {
            let mut command = command.clone();
            if let Some(var) = exit_code_env {
                command.env.insert(var.clone(), exit_code.to_string());
            }
            if let Err(err) = run_oneshot_command_within(
                &self.unit,
                &command,
                &self.logs,
                &self.log_name,
                *timeout,
            )
            .await
            {
                tracing::warn!(unit = %self.unit.name, "ExecStopPost command failed: {err}");
            }
        }
    }
}

/// [`StopPost::run`], if there is one.
async fn stop_post(post: &Option<StopPost>, exit_code: &str) {
    if let Some(post) = post {
        post.run(exit_code).await;
    }
}

/// How a unit's build step ended, as reported to the manager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildOutcome {
    Succeeded,
    /// A command of the build failed: its program (a shell command's line),
    /// and its exit code, or -1 if terminated by a signal or not spawned.
    Failed {
        program: String,
        code: i32,
    },
}

/// The pid of a build's current command, shared with the task running the
/// build: 0 while it has none.
pub(crate) type BuildPid = Arc<AtomicU32>;

/// Spawn `steps`, the build of `unit` (its `exec_build_pre`, then its
/// `exec_build`), and return the sender that cancels it and the pid its
/// current command has. They run one after the other, each once the one
/// before has succeeded. Their output joins the event stream as
/// [`SupervisorEvent::Output`], and the build's end is reported as
/// [`ManagerCommand::BuildFinished`] — unless it was cancelled, in which case
/// the running command's process tree is killed and nothing is reported.
///
/// The first command failing to spawn is an error here; a later one's is
/// reported as the build failing.
pub(crate) fn spawn_build(
    unit: &Unit,
    steps: Vec<CommandSpec>,
    instance: InstanceId,
    incarnation: u64,
    generation: u64,
    events: &EventSink,
    manager_tx: mpsc::Sender<ManagerCommand>,
) -> Result<(oneshot::Sender<()>, BuildPid), ManagerError> {
    let mut steps = steps.into_iter();
    let first = steps.next().expect("a build has a command");
    let events = events.weak();
    let started = spawn_build_step(unit, &first, instance, generation, &events)?;
    let pid: BuildPid = Arc::new(AtomicU32::new(started.0.id().unwrap_or(0)));

    let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
    let unit = unit.clone();
    let shared_pid = pid.clone();
    tokio::spawn(async move {
        let mut current = Some((first, started));
        let outcome = loop {
            let Some((spec, (mut child, pumps))) = current.take() else {
                break BuildOutcome::Succeeded;
            };
            tokio::select! {
                status = child.wait() => {
                    // The pumps are joined before the next step or the
                    // report, so a consumer sees all of a step's output ahead
                    // of what follows it.
                    for pump in pumps {
                        let _ = pump.await;
                    }
                    let code = match status {
                        Ok(s) if s.success() => None,
                        Ok(s) => Some(s.code().unwrap_or(-1)),
                        Err(_) => Some(-1),
                    };
                    if let Some(code) = code {
                        break BuildOutcome::Failed { program: spec.program, code };
                    }
                }
                // Fired by a stop, or dropped along with the unit's runtime
                // entry: either way the build is no longer wanted.
                _ = &mut cancel_rx => {
                    let _ = child.kill_tree();
                    let _ = child.wait().await;
                    return;
                }
            }
            let Some(next) = steps.next() else {
                break BuildOutcome::Succeeded;
            };
            match spawn_build_step(&unit, &next, instance, generation, &events) {
                Ok(started) => {
                    shared_pid.store(started.0.id().unwrap_or(0), Ordering::Relaxed);
                    current = Some((next, started));
                }
                Err(err) => {
                    tracing::warn!(unit = %unit.name, "{err}");
                    break BuildOutcome::Failed {
                        program: next.program,
                        code: -1,
                    };
                }
            }
        };
        shared_pid.store(0, Ordering::Relaxed);
        let _ = manager_tx
            .send(ManagerCommand::BuildFinished {
                instance,
                incarnation,
                outcome,
            })
            .await;
    });
    Ok((cancel_tx, pid))
}

/// Spawn one command of `unit`'s build, with pumps forwarding its output to
/// the event stream.
fn spawn_build_step(
    unit: &Unit,
    spec: &CommandSpec,
    instance: InstanceId,
    generation: u64,
    events: &WeakEventSink,
) -> Result<(Child, Vec<tokio::task::JoinHandle<()>>), ManagerError> {
    let mut cmd = build_command(unit, spec);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut child =
        encore_os::process::spawn_supervised(cmd).map_err(|source| ManagerError::Spawn {
            unit: unit.name.clone(),
            program: spec.program.clone(),
            source,
        })?;
    let mut pumps = Vec::new();
    if let Some(out) = child.take_stdout() {
        pumps.push(tokio::spawn(pump_output(
            out,
            unit.name.clone(),
            instance,
            generation,
            OutputStream::Stdout,
            events.clone(),
        )));
    }
    if let Some(err) = child.take_stderr() {
        pumps.push(tokio::spawn(pump_output(
            err,
            unit.name.clone(),
            instance,
            generation,
            OutputStream::Stderr,
            events.clone(),
        )));
    }
    Ok((child, pumps))
}

/// The built-in [`UnitExecutor`]: a supervised long-running OS process. This is
/// what [`Unit::new`](crate::Unit::new) wraps, so the historical "a unit is a
/// process" behaviour is just the default executor.
#[derive(Debug, Clone)]
pub struct ProcessExec {
    /// The main command to run.
    pub command: CommandSpec,
}

impl ProcessExec {
    /// A process executor for the given main command.
    pub fn new(command: CommandSpec) -> Self {
        ProcessExec { command }
    }
}

impl From<CommandSpec> for ProcessExec {
    fn from(command: CommandSpec) -> Self {
        ProcessExec { command }
    }
}

#[async_trait]
impl UnitExecutor for ProcessExec {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        spawn_supervised(&self.command, &cx)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Spawn a supervised OS process for `spec` and return a [`Running`] handle.
///
/// The command is built from `cx.unit`'s environment and working directory
/// layered with `spec`'s own; stdout/stderr are captured and written to the
/// unit's process log file. A supervision task reports an unsolicited exit to
/// the manager via `cx.manager_tx`, tagged with `cx.incarnation`.
///
/// This is the primitive [`ProcessExec`] uses; other executors (e.g. a service
/// executor that builds its command at start time) can call it directly instead
/// of reimplementing process supervision.
pub fn spawn_supervised(spec: &CommandSpec, cx: &StartContext<'_>) -> Result<Running, ExecError> {
    let unit = cx.unit;
    let mut cmd = build_command(unit, spec);
    let service_instance_id = assign_launch_id(&mut cmd);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    let mut child = encore_os::process::spawn_supervised(cmd).map_err(|source| {
        ExecError::with_source(
            format!("failed to spawn {} for unit {}", spec.program, unit.name),
            source,
        )
    })?;
    let pid = child.id();

    let output = pump_to_log_file(
        &mut child,
        cx.process_logs,
        cx.log_name,
        &service_instance_id,
    );
    let post = (!unit.exec_stop_post.is_empty()).then(|| StopPost {
        unit: unit.clone(),
        logs: cx.process_logs.clone(),
        log_name: cx.log_name.clone(),
    });

    let (control_tx, control_rx) = mpsc::channel(8);
    tokio::spawn(run_process_task(
        unit.name.clone(),
        cx.instance,
        cx.incarnation,
        child,
        output,
        cx.manager_tx.clone(),
        control_rx,
        post,
    ));

    let handle = ProcessHandle {
        pid,
        incarnation: cx.incarnation,
        control: control_tx,
    };
    Ok(Running {
        pid,
        service_instance_id: Some(service_instance_id),
        incarnation: cx.incarnation,
        // Terminating returns once the process has actually exited; map the
        // (cancelled) receiver to `None` if the task is already gone.
        stop: Box::new(move |grace| -> BoxFuture<'static, Option<ExitInfo>> {
            Box::pin(async move {
                match handle.terminate(grace) {
                    Some(rx) => rx.await.ok(),
                    None => None,
                }
            })
        }),
    })
}

fn assign_launch_id(cmd: &mut Command) -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    cmd.env(SERVICE_INSTANCE_ID_ENV, &id);
    id
}

/// Drain `child`'s piped stdout and stderr into `unit`'s process log file.
fn pump_to_log_file(child: &mut Child, logs: &LogFiles, unit: &UnitName, instance: &str) -> Output {
    let mut file = logs.file(unit);
    file.instance = Some(instance.into());
    let mut output = Output::new(&file);
    if let Some(stdout) = child.take_stdout() {
        output.push(logs.spawn_pump(stdout, Stream::Stdout, file.clone()));
    }
    if let Some(stderr) = child.take_stderr() {
        output.push(logs.spawn_pump(stderr, Stream::Stderr, file));
    }
    output
}

/// The supervision task for one running process. See the module docs.
///
/// Once the process has exited, whatever ended it, `post` runs before the
/// exit is reported or the stop that ended it answered.
#[allow(clippy::too_many_arguments)]
async fn run_process_task(
    unit: UnitName,
    instance: InstanceId,
    incarnation: u64,
    mut child: Child,
    output: Output,
    manager_tx: mpsc::Sender<ManagerCommand>,
    mut control_rx: mpsc::Receiver<ProcessCommand>,
    post: Option<StopPost>,
) {
    // Exactly one of these happens: the child exits on its own, the manager
    // asks us to stop it, or the handle is dropped. Either way the task is
    // then done.
    tokio::select! {
        status = child.wait() => {
            // The process exited on its own; report it for restart policy,
            // once what it printed is in its file.
            let code = status.as_ref().ok().and_then(|s| s.code());
            let exit = exit_info(code, unsolicited_reason(&status));
            output.written(EXIT_OUTPUT_TIMEOUT).await;
            // A signal's end has no code to tell.
            stop_post(&post, &code.map(|c| c.to_string()).unwrap_or_default()).await;
            let _ = manager_tx
                .send(ManagerCommand::ProcessExited { instance, incarnation, exit })
                .await;
        }
        cmd = control_rx.recv() => {
            // A manager-initiated stop: signal, reap, and reply. We deliberately
            // do *not* send ProcessExited — the manager already knows.
            match cmd {
                Some(ProcessCommand::Terminate { grace, done }) => {
                    let exit = terminate(&mut child, grace).await;
                    stop_post(&post, "").await;
                    let _ = done.send(exit);
                }
                Some(ProcessCommand::Kill { done }) => {
                    // Stop the group, including descendants started by wrappers.
                    let _ = child.kill_tree();
                    let status = child.wait().await;
                    let exit = exit_info(status.ok().and_then(|s| s.code()), ExitReason::KilledByManager);
                    stop_post(&post, "").await;
                    let _ = done.send(exit);
                }
                // The handle is gone, so nothing can ask this process to stop
                // any more. Left running it would be a process nobody knows
                // of, holding its port and, through this task, the manager
                // open: stop it now.
                None => {
                    tracing::warn!(unit = %unit, "process handle dropped while it ran; stopping it");
                    terminate(&mut child, ORPHAN_GRACE).await;
                    stop_post(&post, "").await;
                }
            }
        }
    }
}

/// Ask the child's process group to stop (`SIGTERM`; Ctrl-Break on Windows),
/// wait up to `grace`, then kill the group if anything is still alive. If it
/// cannot be asked, it is killed at once.
async fn terminate(child: &mut Child, grace: Duration) -> ExitInfo {
    if child.id().is_some() {
        match child.terminate_tree().await {
            Ok(()) => {
                tokio::select! {
                    status = child.wait_tree() => {
                        // It stopped. On Unix that is the leader: anything
                        // else in the group has been asked too and is on its
                        // own timeline; we do not hold the stop open for it.
                        // On Windows it is the whole job, as the leader may be
                        // a wrapper Ctrl-Break ends at once (`uv run`) while
                        // what it started finishes its work.
                        return exit_info(status.ok().and_then(|s| s.code()), ExitReason::KilledByManager);
                    }
                    _ = tokio::time::sleep(grace) => {
                        // Still running after the grace period; escalate below.
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "could not ask the process to stop; killing it");
            }
        }
    }

    let _ = child.kill_tree();
    let status = child.wait().await;
    exit_info(
        status.ok().and_then(|s| s.code()),
        ExitReason::KilledByManager,
    )
}

fn exit_info(code: Option<i32>, reason: ExitReason) -> ExitInfo {
    ExitInfo {
        code,
        reason,
        at: SystemTime::now(),
    }
}

/// Classify an unsolicited exit: a reported code means a normal exit, otherwise
/// it was a signal (or `wait` itself errored).
fn unsolicited_reason(status: &std::io::Result<std::process::ExitStatus>) -> ExitReason {
    match status {
        Ok(s) if s.code().is_some() => ExitReason::Exited,
        Ok(_) => ExitReason::Signaled,
        Err(_) => ExitReason::StartFailed,
    }
}

/// Build a [`Command`] from a unit and one of its command specs, layering the
/// command's own env over the unit's and resolving the working directory.
///
/// The three environment layers apply in widening-specificity order over
/// whichever base [`Unit::base_env`] selects: this process's environment when
/// it is `None`, or exactly that map when it is set.
fn build_command(unit: &Unit, spec: &CommandSpec) -> Command {
    let mut cmd = match spec.shell {
        true => shell_command(&spec.program),
        false => {
            let mut cmd = Command::new(&spec.program);
            cmd.args(&spec.args);
            cmd
        }
    };
    if let Some(base) = &unit.base_env {
        // Replace rather than extend: the point of a base env is that the
        // manager's own environment is not the one that should apply, so
        // leaking its leftovers through would defeat it.
        cmd.env_clear();
        cmd.envs(base.iter());
    }
    cmd.envs(&unit.env);
    cmd.envs(&spec.env);
    if let Some(dir) = spec.working_dir.as_ref().or(unit.working_dir.as_ref()) {
        // Without a verbatim `\\?\` prefix, which a canonicalized path has on
        // Windows: a process takes its working directory as it is given, and
        // not every program resolves paths against one in that form (`bun run`
        // finds neither a script's file nor `node_modules/.bin` from it). It
        // stays when the path needs it, as one too long for the plain form.
        cmd.current_dir(dunce::simplified(dir));
    }
    cmd
}

/// The command running `line` with the platform's shell: `sh -c`.
#[cfg(not(windows))]
fn shell_command(line: &str) -> Command {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(line);
    cmd
}

/// On Windows, `cmd.exe /d /s /c "<line>"`: with `/s`, cmd strips the outer
/// quotes and runs what is between them as written, which Rust's argument
/// quoting would not leave alone. `/d` skips AutoRun commands.
#[cfg(windows)]
fn shell_command(line: &str) -> Command {
    let mut cmd = Command::new("cmd.exe");
    cmd.args(["/d", "/s", "/c"]).raw_arg(format!("\"{line}\""));
    cmd
}

/// Drain a build step's output stream, forwarding each raw chunk as an
/// [`OutputEvent`] until EOF (or until the sink is gone). Chunks are *not*
/// line-aligned; consumers reassemble lines if they want them.
async fn pump_output<R: AsyncRead + Unpin>(
    mut reader: R,
    unit: UnitName,
    instance: InstanceId,
    generation: u64,
    stream: OutputStream,
    events: WeakEventSink,
) {
    let mut buf = BytesMut::with_capacity(OUTPUT_CHUNK);
    loop {
        // Ensure spare capacity, then read directly into the buffer's tail.
        buf.reserve(OUTPUT_CHUNK);
        let n = match reader.read_buf(&mut buf).await {
            Ok(0) => break, // EOF
            Ok(n) => n,
            Err(_) => break, // treat read errors as end of stream
        };

        // Stop once the supervisor (and its strong sink) is gone; a leftover
        // process can't keep the event stream alive past it.
        let Some(sink) = events.upgrade() else {
            break;
        };

        let event = OutputEvent {
            seq: sink.next_seq(),
            unit: unit.clone(),
            instance,
            generation,
            stream,
            bytes: buf.split_to(n).freeze(),
            timestamp: SystemTime::now(),
        };
        sink.emit_output(SupervisorEvent::Output(event)).await;
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_working_directory_loses_its_verbatim_prefix() {
        let spec = CommandSpec::new("bun", ["run", "start"]);
        let mut unit = Unit::new("web", spec.clone());
        unit.working_dir = Some(r"\\?\C:\app\web".into());
        let cmd = build_command(&unit, &spec);
        assert_eq!(
            cmd.as_std().get_current_dir(),
            Some(std::path::Path::new(r"C:\app\web"))
        );
    }
}
