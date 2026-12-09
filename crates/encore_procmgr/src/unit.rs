//! Declarative unit configuration — the *desired* state the manager reconciles
//! towards. Nothing here touches a running process; these are plain values that
//! compare with `==` so the reconciler can diff an old config against a new one
//! (see [`crate::reconcile`]).

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::executor::UnitExecutor;
use crate::process::ProcessExec;

/// A type-safe unit identifier, so names aren't passed around as bare strings.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UnitName(pub String);

impl UnitName {
    pub fn new(name: impl Into<String>) -> Self {
        UnitName(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for UnitName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for UnitName {
    fn from(s: &str) -> Self {
        UnitName(s.to_string())
    }
}

impl From<String> for UnitName {
    fn from(s: String) -> Self {
        UnitName(s)
    }
}

impl From<&UnitName> for UnitName {
    fn from(n: &UnitName) -> Self {
        n.clone()
    }
}

/// A single command to run: the `ExecStart`, an `ExecStartPre`, an `ExecStop`,
/// etc. The same shape is used both for the long-running main process and for
/// the short-lived lifecycle hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    /// Environment applied on top of the unit's environment, just for this
    /// command.
    pub env: BTreeMap<String, String>,
    /// Overrides the unit's working directory for this command.
    pub working_dir: Option<PathBuf>,
    /// If `true`, a non-zero exit from this command does not abort the
    /// containing operation (the systemd `-` prefix). Has no effect on the main
    /// `ExecStart` process.
    pub ignore_failure: bool,
    /// If `true`, `program` is a command line run by the platform's shell —
    /// `sh -c` on Unix, `cmd.exe /d /s /c` on Windows — as written, and
    /// `args` is empty. See [`CommandSpec::shell`].
    pub shell: bool,
}

impl CommandSpec {
    /// A command with no per-command env, working dir override, and where
    /// failure aborts the operation.
    pub fn new<I, S>(program: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        CommandSpec {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
            env: BTreeMap::new(),
            working_dir: None,
            ignore_failure: false,
            shell: false,
        }
    }

    /// A command line run by the platform's shell: `sh -c <line>` on Unix,
    /// `cmd.exe /d /s /c "<line>"` on Windows, which runs what is between the
    /// quotes as written. Messages name it by its line.
    pub fn shell(line: impl Into<String>) -> Self {
        CommandSpec {
            shell: true,
            ..CommandSpec::new(line, Vec::<String>::new())
        }
    }

    /// Marks this command's failure as non-fatal to the containing operation.
    pub fn ignoring_failure(mut self) -> Self {
        self.ignore_failure = true;
        self
    }
}

/// Commands a unit runs once its main process has exited, whatever ended it:
/// it exited or crashed, or the manager stopped it — for a stop, a restart, or
/// failing its readiness probe (systemd's `ExecStopPost`). They run in order,
/// in the process's supervision, so the exit is reported — and a stop finishes,
/// and a restart begins — once they are done; their output goes to the unit's
/// process log file. Their failure is logged and changes nothing.
///
/// Run for a process spawned by [`spawn_supervised`](crate::spawn_supervised)
/// (the [`ProcessExec`](crate::ProcessExec) executor's): an executor that runs
/// no process has no exit to run them after. Not run if the manager itself
/// goes away while the process runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecStopPost {
    pub commands: Vec<CommandSpec>,
    /// The variable each command is given the process's exit code in: its
    /// code when it exited on its own, and empty when the manager stopped it
    /// or a signal ended it. `None` gives it none.
    pub exit_code_env: Option<String>,
    /// How long each command may run before it is killed, so that a stop
    /// never hangs on one. `None` waits for it.
    pub timeout: Option<Duration>,
}

impl ExecStopPost {
    /// Whether there is nothing to run.
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }
}

/// How a unit relates to other units, both for ordering and for liveness.
///
/// Only the three relationships that cover most practical needs are modelled;
/// the richer systemd zoo (`Wants`, `PartOf`, `Conflicts`, …) is intentionally
/// omitted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dependencies {
    /// Units that must be started (and stay up) for this unit to start. If a
    /// required dependency fails to start, starting this unit fails. Starting
    /// this unit pulls its `requires` in transitively.
    pub requires: BTreeSet<UnitName>,
    /// Ordering only: if these units are also being started, order them before
    /// this one. Unlike `requires`, this does *not* pull a unit in, and a
    /// missing target is ignored.
    pub after: BTreeSet<UnitName>,
    /// If a unit listed here stops or is removed, this unit is stopped too.
    pub binds_to: BTreeSet<UnitName>,
}

/// What to do when a unit's main process exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RestartPolicy {
    /// Never restart automatically.
    #[default]
    Never,
    /// Restart only when the process exits non-zero or is killed by a signal.
    OnFailure,
    /// Always restart, even on a clean exit.
    Always,
}

/// How the manager decides that a started unit is serving.
///
/// A unit with a readiness check stays [`Starting`](crate::UnitState::Starting)
/// after it is spawned and only becomes [`Active`](crate::UnitState::Active) —
/// and only then resolves the `start` that brought it up — once the probe
/// passes. It is probed once per start, and stays ready until it stops. A unit
/// that does not pass within [`timeout`](Self::timeout) is stopped, and its
/// restart policy applies as if it had failed. A unit without readiness is
/// ready as soon as it is spawned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub probe: Probe,
    /// How long the unit has to pass the probe. `None` waits for as long as the
    /// unit stays alive.
    pub timeout: Option<Duration>,
    /// How long to wait between failed attempts.
    pub interval: Duration,
    /// Whether what the probe checks is the unit's own: nothing else may serve
    /// there. A start that finds something already serving there fails before
    /// the unit is spawned, since the probe could not tell the unit from it.
    pub owned: bool,
}

impl Readiness {
    /// A readiness check with the given probe, a 60s timeout and a 100ms
    /// interval, of something the unit may not own.
    pub fn new(probe: Probe) -> Self {
        Readiness {
            probe,
            timeout: Some(Duration::from_secs(60)),
            interval: Duration::from_millis(100),
            owned: false,
        }
    }

    /// Ready once the process has stayed up for `duration`, with no timeout.
    pub fn alive(duration: Duration) -> Self {
        Readiness {
            probe: Probe::Alive(duration),
            timeout: None,
            interval: duration,
            owned: false,
        }
    }
}

/// A readiness check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// Passes once a TCP connection to the address succeeds.
    Tcp(SocketAddr),
    /// Passes once a TCP connection to any of the addresses succeeds: for a
    /// server that may listen on any one of them, such as a dev server told
    /// to listen on `localhost`, which is `127.0.0.1` on some machines and
    /// `::1` on others.
    TcpAny(Vec<SocketAddr>),
    /// Passes once an HTTP/1.1 `GET` of `path` answers with a 2xx or 3xx
    /// status.
    Http { addr: SocketAddr, path: String },
    /// Passes once a connection to the unix socket at the path succeeds: for
    /// a server reached only through the filesystem. Never passes where
    /// there are no unix sockets.
    Unix(PathBuf),
    /// Passes once the process has stayed up for the duration: for a process
    /// that serves nothing a probe could reach, such as a worker. One that
    /// exits sooner fails its start. It is attempted once, whatever the
    /// readiness's interval, and needs a timeout longer than the duration.
    Alive(Duration),
}

impl Probe {
    /// Where the probe connects, for messages.
    pub fn target(&self) -> String {
        match self {
            Probe::Tcp(addr) | Probe::Http { addr, .. } => addr.to_string(),
            Probe::TcpAny(addrs) => addrs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(" or "),
            Probe::Unix(path) => path.display().to_string(),
            Probe::Alive(duration) => format!("staying up for {duration:?}"),
        }
    }
}
/// A declarative description of something the manager can run.
///
/// Two `Unit`s compare equal iff every field *except* [`Unit::exec`] matches; the
/// executor is treated as determined by the unit name (see [`crate::executor`]).
/// The reconciler relies on this equality to detect added/removed/unchanged
/// units, and [`crate::reconcile::classify_unit_change`] decides which field
/// changes require a restart.
#[derive(Debug, Clone)]
pub struct Unit {
    pub name: UnitName,
    pub description: Option<String>,
    /// The build step: a command run to completion before anything else when
    /// the unit starts, with the unit [`Building`](crate::UnitState::Building)
    /// meanwhile. Its output joins the event stream tagged
    /// [`OutputSource::Build`](crate::OutputSource::Build), and a non-zero exit
    /// fails the start without spawning the unit. `None` (the default) skips
    /// straight to starting.
    ///
    /// Unlike `exec_start_pre`, a build does not hold up the manager: other
    /// units keep being served while it runs, and stopping the unit cancels it.
    pub exec_build: Option<CommandSpec>,
    /// Commands run to completion, in order, ahead of the build step each
    /// time the unit starts, as part of the build: with the unit
    /// [`Building`](crate::UnitState::Building), off the manager, their
    /// output joining the build's, and a non-zero exit failing the start as a
    /// failed build does, naming the command. A unit with these and no
    /// `exec_build` still builds, running just these.
    pub exec_build_pre: Vec<CommandSpec>,
    /// Commands run, in order, before the unit is started.
    pub exec_start_pre: Vec<CommandSpec>,
    /// How the unit is executed — a supervised process
    /// ([`ProcessExec`](crate::process::ProcessExec)) or a caller-defined
    /// executor. Excluded from equality (see the type docs).
    pub exec: Arc<dyn UnitExecutor>,
    /// Commands run, in order, after the unit has been started.
    pub exec_start_post: Vec<CommandSpec>,
    /// Commands run when stopping, before the main process is signalled.
    pub exec_stop: Vec<CommandSpec>,
    /// Commands run once the main process has exited, whatever ended it. See
    /// [`ExecStopPost`].
    pub exec_stop_post: ExecStopPost,
    /// Commands run to reload the unit in place. If empty, a config change that
    /// would otherwise reload instead forces a restart.
    pub exec_reload: Vec<CommandSpec>,
    /// The environment processes start from, *replacing* the one the manager
    /// process itself inherited. `None` (the default) inherits it.
    ///
    /// This exists because a manager can be long-lived and detached from the
    /// session that wants the work done — a daemon's own environment is
    /// whatever shell happened to start it, which may be arbitrarily stale.
    /// Supplying the requesting session's environment here makes a process
    /// behave as if launched from that shell, `PATH` included. Shared by
    /// [`Arc`] because every unit in one session carries the same map.
    ///
    /// [`env`](Self::env) and a command's [`CommandSpec::env`] still layer on
    /// top, so per-unit and per-command values win over the base.
    pub base_env: Option<Arc<BTreeMap<String, String>>>,
    /// Environment applied to the main process and to every lifecycle command
    /// (a command's own [`CommandSpec::env`] layers on top).
    pub env: BTreeMap<String, String>,
    pub working_dir: Option<PathBuf>,
    pub dependencies: Dependencies,
    pub restart: RestartPolicy,
    /// How long to wait before an automatic restart. With
    /// [`restart_delay_max`](Self::restart_delay_max) set, the delay before the
    /// first one.
    pub restart_delay: Duration,
    /// Doubles the delay on each further restart, up to this. `None` (the
    /// default) keeps every delay at [`restart_delay`](Self::restart_delay).
    pub restart_delay_max: Option<Duration>,
    /// Cap on automatic restarts before giving up and marking the unit failed.
    /// `None` means no cap. Counts the restarts within
    /// [`restart_window`](Self::restart_window), or those since the unit was
    /// last ready if there are more, and is reset by an explicit
    /// start/restart/stop.
    pub max_restarts: Option<u32>,
    /// Only restarts this recent count towards
    /// [`max_restarts`](Self::max_restarts) and the backoff — unless the unit
    /// has not been ready since, so that one which never turns ready gives up
    /// however slowly it fails. `None` (the default) counts every restart
    /// since the last explicit start.
    pub restart_window: Option<Duration>,
    /// How to tell that the unit is serving. `None` (the default) means as soon
    /// as it is started.
    pub readiness: Option<Readiness>,
    /// How long to wait after `SIGTERM` before escalating to `SIGKILL`.
    pub stop_timeout: Duration,
    /// At most one instance up or on its way down: a start waits for one that
    /// is stopping, and a change to the definition restarts (or reloads) a
    /// running instance. The default, and what a unit holding a fixed port or
    /// a data directory needs.
    ///
    /// When `false`, instances overlap: a start does not wait for one that is
    /// stopping, [`Manager::start_instance`](crate::Manager::start_instance)
    /// brings one up beside a running one, a definition change reaches only
    /// the instances started after it, and each instance writes a process log
    /// file of its own. See `docs/adr/0001-a-unit-runs-as-instances.md`.
    pub exclusive: bool,
}

impl Unit {
    /// A minimal process unit with just a name and a main command; all other
    /// fields take their defaults (no hooks, no deps, [`RestartPolicy::Never`]).
    /// The command is run by the built-in [`ProcessExec`](crate::process::ProcessExec).
    pub fn new(name: impl Into<UnitName>, exec_start: CommandSpec) -> Self {
        Self::with_exec(name, Arc::new(ProcessExec::new(exec_start)))
    }

    /// A minimal unit with a caller-provided executor; all other fields take
    /// their defaults. Use this for units that aren't supervised OS processes
    /// (e.g. infrastructure resources).
    pub fn with_exec(name: impl Into<UnitName>, exec: Arc<dyn UnitExecutor>) -> Self {
        Unit {
            name: name.into(),
            description: None,
            exec_build: None,
            exec_build_pre: Vec::new(),
            exec_start_pre: Vec::new(),
            exec,
            exec_start_post: Vec::new(),
            exec_stop: Vec::new(),
            exec_stop_post: ExecStopPost::default(),
            exec_reload: Vec::new(),
            base_env: None,
            env: BTreeMap::new(),
            working_dir: None,
            dependencies: Dependencies::default(),
            restart: RestartPolicy::Never,
            restart_delay: Duration::from_secs(1),
            restart_delay_max: None,
            max_restarts: None,
            restart_window: None,
            readiness: None,
            stop_timeout: Duration::from_secs(10),
            exclusive: true,
        }
    }

    /// The delay before the `attempt`th automatic restart (counting from 1)
    /// within the restart window.
    pub fn restart_delay_for(&self, attempt: u32) -> Duration {
        let Some(max) = self.restart_delay_max else {
            return self.restart_delay;
        };
        let mut delay = self.restart_delay;
        for _ in 1..attempt {
            if delay.is_zero() || delay >= max {
                break;
            }
            delay = delay.saturating_mul(2);
        }
        delay.min(max)
    }

    /// The main [`CommandSpec`] if this unit runs a process (its executor is the
    /// built-in [`ProcessExec`](crate::process::ProcessExec)); `None` for units
    /// with a custom executor.
    pub fn process_command(&self) -> Option<&CommandSpec> {
        self.exec
            .as_any()
            .downcast_ref::<ProcessExec>()
            .map(|p| &p.command)
    }
}

impl PartialEq for Unit {
    /// Compares every field *except* [`Unit::exec`]; the executor is treated as
    /// determined by the unit name (see [`crate::executor`]).
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.description == other.description
            && self.exec_build == other.exec_build
            && self.exec_build_pre == other.exec_build_pre
            && self.exec_start_pre == other.exec_start_pre
            && self.exec_start_post == other.exec_start_post
            && self.exec_stop == other.exec_stop
            && self.exec_stop_post == other.exec_stop_post
            && self.exec_reload == other.exec_reload
            && self.base_env == other.base_env
            && self.env == other.env
            && self.working_dir == other.working_dir
            && self.dependencies == other.dependencies
            && self.restart == other.restart
            && self.restart_delay == other.restart_delay
            && self.restart_delay_max == other.restart_delay_max
            && self.max_restarts == other.max_restarts
            && self.restart_window == other.restart_window
            && self.readiness == other.readiness
            && self.stop_timeout == other.stop_timeout
            && self.exclusive == other.exclusive
    }
}

impl Eq for Unit {}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(delay_ms: u64, max_ms: Option<u64>) -> Unit {
        let mut unit = Unit::new("svc", CommandSpec::new("true", Vec::<String>::new()));
        unit.restart_delay = Duration::from_millis(delay_ms);
        unit.restart_delay_max = max_ms.map(Duration::from_millis);
        unit
    }

    fn delays(unit: &Unit, attempts: u32) -> Vec<u64> {
        (1..=attempts)
            .map(|attempt| unit.restart_delay_for(attempt).as_millis() as u64)
            .collect()
    }

    #[test]
    fn without_a_max_the_delay_is_fixed() {
        assert_eq!(delays(&unit(200, None), 4), [200, 200, 200, 200]);
    }

    #[test]
    fn the_delay_doubles_up_to_the_max() {
        assert_eq!(
            delays(&unit(200, Some(1_000)), 5),
            [200, 400, 800, 1_000, 1_000]
        );
    }

    #[test]
    fn a_max_below_the_initial_delay_caps_it() {
        assert_eq!(delays(&unit(500, Some(100)), 2), [100, 100]);
    }

    #[test]
    fn a_zero_delay_stays_zero_however_many_attempts() {
        assert_eq!(
            unit(0, Some(1_000)).restart_delay_for(u32::MAX),
            Duration::ZERO
        );
    }

    #[test]
    fn a_huge_attempt_count_saturates_at_the_max() {
        let unit = unit(200, Some(30_000));
        assert_eq!(unit.restart_delay_for(u32::MAX), Duration::from_secs(30));
    }
}
