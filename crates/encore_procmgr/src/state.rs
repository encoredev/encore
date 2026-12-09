//! Runtime (actual) state, kept strictly separate from the declarative [`Unit`]
//! config. The manager actor is the sole owner of every value here; nothing in
//! this module is shared across tasks.

use std::collections::{BTreeMap, VecDeque};
use std::time::SystemTime;

use tokio::sync::oneshot;
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::executor::Running;
use crate::unit::{Unit, UnitName};

/// Where a unit is in its lifecycle.
///
/// ```text
/// Inactive ──start──▶ Building ──▶ Starting ──▶ Active ──reload──▶ Reloading ──▶ Active
///                        │            │            │                                │
///                        │ fail       │ fail       │ stop                           │ fail
///                        ▼            ▼            ▼                                ▼
///                      Failed       Failed      Stopping ──▶ Inactive            Failed
/// ```
///
/// `Building` is entered only by units with an [`exec_build`] step; without one
/// a start goes straight to `Starting`. A unit with a [`readiness`] probe stays
/// `Starting` until the probe passes, so for it `Active` means *ready*; a unit
/// without one is `Active` as soon as it has been spawned.
///
/// [`exec_build`]: crate::unit::Unit::exec_build
/// [`readiness`]: crate::unit::Unit::readiness
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnitState {
    /// Not running and not scheduled to run.
    Inactive,
    /// The unit's build step is running; nothing has been spawned yet.
    Building,
    /// Lifecycle pre-hooks or the spawn are in progress, the unit has been
    /// spawned but its readiness probe has not passed yet, or an automatic
    /// restart is pending.
    Starting,
    /// The main process is running — and, for a unit with a readiness probe,
    /// has been observed ready.
    Active,
    /// An in-place `ExecReload` is in progress.
    Reloading,
    /// A stop is in progress (running `ExecStop` / awaiting termination).
    Stopping,
    /// The unit exited unexpectedly (or hit its restart cap) and is not running.
    ///
    /// The manager has given up on it: a failed unit stays failed until it is
    /// explicitly started again. A consumer that must not outlive its units
    /// treats entering this state as fatal.
    Failed,
}

impl UnitState {
    /// Whether a process exists or is being brought up — i.e. starting it again
    /// would be redundant.
    pub fn is_up(self) -> bool {
        matches!(
            self,
            UnitState::Active | UnitState::Building | UnitState::Starting | UnitState::Reloading
        )
    }
}

/// Why a unit's main process stopped running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// The process exited on its own (cleanly or with a non-zero code).
    Exited,
    /// The process was terminated by a signal.
    Signaled,
    /// The process could not be spawned, or a pre-start hook failed.
    StartFailed,
    /// The unit's build step failed, so nothing was spawned.
    BuildFailed,
    /// The manager asked the process to stop (`SIGTERM`/`SIGKILL`).
    KilledByManager,
    /// The unit did not pass its readiness probe in time, and the manager
    /// stopped it.
    NotReady,
}

/// A record of how and when a unit's main process last stopped.
#[derive(Debug, Clone)]
pub struct ExitInfo {
    /// The exit code, if the process exited normally. `None` if killed by a
    /// signal or never successfully spawned.
    pub code: Option<i32>,
    pub reason: ExitReason,
    pub at: SystemTime,
}

impl ExitInfo {
    /// Whether the unit ended cleanly: exited with code 0, and not because it
    /// failed its readiness probe.
    pub fn is_success(&self) -> bool {
        self.code == Some(0) && self.reason != ExitReason::NotReady
    }
}

/// Identifies one [`Instance`] of a unit. Unique within a manager, and never
/// used twice: a caller can take one up front with
/// [`Manager::instance_id`](crate::Manager::instance_id), so that it knows the
/// id before any event about the instance arrives. Ordered by how new the
/// instance is: one with a higher id is newer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InstanceId(pub u64);

impl std::fmt::Display for InstanceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What a unit's instances share: the automatic restarts counted against its
/// restart policy. Everything else about a unit at runtime is its instances'.
#[derive(Default)]
pub struct UnitRuntime {
    /// Number of automatic restarts since the last explicit start.
    pub restarts: u32,
    /// When the automatic restarts inside the unit's
    /// [`restart_window`](crate::Unit::restart_window) happened, oldest first.
    /// Empty for a unit without a window.
    pub recent_restarts: VecDeque<Instant>,
    /// Automatic restarts since the unit was last ready. These count towards
    /// [`max_restarts`](crate::Unit::max_restarts) however far apart they are,
    /// so a unit that never turns ready gives up even when each attempt
    /// outlasts the restart window.
    pub restarts_since_ready: u32,
}

/// One start of a unit, from being started until it is down: the definition it
/// was started from, where it is in its lifecycle, and what runs. See
/// `docs/adr/0001-a-unit-runs-as-instances.md`.
pub struct Instance {
    pub id: InstanceId,
    pub unit: UnitName,
    /// The unit's definition when the instance was started. A later change to
    /// the definition does not reach a running instance.
    pub definition: Unit,
    pub state: UnitState,
    /// The config generation the instance was started under.
    pub generation: u64,
    /// The handle for the running instance, if any — a supervised process or a
    /// caller-defined executor's [`Running`]. `None` whenever it is not running
    /// (not yet spawned, down, or awaiting an automatic restart).
    pub process: Option<Running>,
    /// How its last process ended, if one has.
    pub last_exit: Option<ExitInfo>,
    /// Whether it has passed its readiness probe. Always `false` while it is
    /// not running.
    pub ready: bool,
    /// The process log file it writes to (see [`crate::process_logs`]): the
    /// unit's own for an exclusive unit, one of its own for an instance of a
    /// unit whose instances overlap.
    pub(crate) log_name: UnitName,
    /// Why it is being brought up, from when a start begins until it is
    /// active or has failed.
    pub(crate) cause: Option<std::sync::Arc<str>>,
    /// The in-flight build step, if it is [`UnitState::Building`].
    pub(crate) build: Option<BuildHandle>,
    /// The in-flight readiness probe, if any. Present exactly while the
    /// instance is spawned but not yet observed ready.
    pub(crate) probe: Option<AbortHandle>,
    /// The stop of the instance that is in flight, if one is. Present exactly
    /// while it is [`UnitState::Stopping`] off the actor.
    pub(crate) stopping: Option<StopInFlight>,
}

/// The manager's handle to a running build step.
pub(crate) struct BuildHandle {
    /// Identifies this build, so a late report from a cancelled one is ignored.
    pub incarnation: u64,
    /// Fired to cancel the build; its task then kills the build process.
    pub cancel: oneshot::Sender<()>,
    /// The id of the build's current process: 0 while it has none.
    pub pid: crate::process::BuildPid,
}

/// A stop of an instance that is under way. It runs off the actor — a process
/// that ignores the request to terminate takes its whole stop timeout to go,
/// and the actor has other units to look after meanwhile — which hears back
/// through [`ManagerCommand::Stopped`](crate::ManagerCommand::Stopped).
pub(crate) struct StopInFlight {
    /// Identifies this stop, so that a report of one something has already
    /// waited out is discarded.
    pub incarnation: u64,
    /// The instance's exit. `None` for a processless unit, or if the stop went
    /// away without reporting.
    pub exit: oneshot::Receiver<Option<ExitInfo>>,
    /// What becomes of the instance once it has stopped.
    pub then: AfterStop,
}

/// What becomes of an instance once its stop has finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AfterStop {
    /// It was asked to stop: it is inactive, and stays so.
    Inactive,
    /// It was stopped for failing its readiness probe: its restart policy
    /// decides, as for a process that failed on its own.
    RestartPolicy,
}

impl Instance {
    pub(crate) fn new(
        id: InstanceId,
        definition: Unit,
        generation: u64,
        log_name: UnitName,
    ) -> Self {
        Instance {
            id,
            unit: definition.name.clone(),
            definition,
            state: UnitState::Inactive,
            generation,
            process: None,
            last_exit: None,
            ready: false,
            log_name,
            cause: None,
            build: None,
            probe: None,
            stopping: None,
        }
    }

    /// Detach the running process, if any: the instance is no longer ready,
    /// and its probe is cancelled. Taking the handle first is what makes any
    /// exit report or probe result still in flight for it stale.
    pub(crate) fn take_process(&mut self) -> Option<Running> {
        self.ready = false;
        if let Some(probe) = self.probe.take() {
            probe.abort();
        }
        self.process.take()
    }

    /// Whether something of it runs or is on its way: a process, a build, a
    /// pending restart, or a stop in flight.
    pub(crate) fn is_live(&self) -> bool {
        self.state.is_up()
            || self.process.is_some()
            || self.build.is_some()
            || self.stopping.is_some()
    }

    /// Whether it is waiting for an automatic restart: marked starting, with
    /// nothing running and nothing on its way.
    pub(crate) fn awaits_restart(&self) -> bool {
        self.state == UnitState::Starting
            && self.process.is_none()
            && self.build.is_none()
            && self.stopping.is_none()
    }
}

/// The complete state owned by the manager actor: the desired config, the
/// actual runtime state, and a monotonically increasing config generation.
pub struct ManagerState {
    /// Desired config, keyed by name.
    pub units: BTreeMap<UnitName, Unit>,
    /// What each unit's instances share, keyed by name.
    pub runtime: BTreeMap<UnitName, UnitRuntime>,
    /// The instances there are, oldest first. An instance is kept until it is
    /// down and another of its unit is newer, or its unit is gone: a unit's
    /// state reads as its current instance's (see [`ManagerState::current`]).
    pub instances: BTreeMap<InstanceId, Instance>,
    /// Bumped on every config reload, so late exit reports from a superseded
    /// process generation can be ignored.
    pub generation: u64,
}

impl ManagerState {
    pub fn new(units: BTreeMap<UnitName, Unit>) -> Self {
        ManagerState {
            units,
            runtime: BTreeMap::new(),
            instances: BTreeMap::new(),
            generation: 0,
        }
    }

    /// The instances of `unit`, oldest first.
    pub fn instances_of<'a>(&'a self, unit: &'a UnitName) -> impl Iterator<Item = &'a Instance> {
        self.instances.values().filter(move |i| &i.unit == unit)
    }

    /// The unit's current instance: its newest that is up, or failing that its
    /// newest — by id, not by when it started (see [`InstanceId`]). A start of
    /// the unit joins it, and the unit's state is its state.
    pub fn current(&self, unit: &UnitName) -> Option<InstanceId> {
        let mut newest = None;
        let mut newest_up = None;
        for instance in self.instances_of(unit) {
            newest = Some(instance.id);
            if instance.state.is_up() {
                newest_up = Some(instance.id);
            }
        }
        newest_up.or(newest)
    }
}

/// A live supervised process, with its launch identity and the PID to measure.
#[derive(Debug, Clone)]
pub struct MeasuredProcess {
    pub unit: UnitName,
    pub instance: InstanceId,
    pub pid: u32,
    pub service_instance_id: String,
}

/// A point-in-time, owned view of one instance. Safe to hand out of the actor.
#[derive(Debug, Clone)]
pub struct InstanceStatus {
    pub id: InstanceId,
    pub state: UnitState,
    /// The OS process id of its main process, if one runs — or, while it is
    /// building, of its build step.
    pub pid: Option<u32>,
    pub last_exit: Option<ExitInfo>,
    /// Whether it is running and has passed its readiness probe.
    pub ready: bool,
}

/// A point-in-time, owned view of a single unit's status. Safe to hand out of
/// the actor (holds no process handles).
#[derive(Debug, Clone)]
pub struct UnitStatus {
    pub name: UnitName,
    pub description: Option<String>,
    /// Its current instance's state; inactive when it has none.
    pub state: UnitState,
    /// The OS process id of the current instance's main process, if any — or,
    /// while it is building, of its build step.
    pub pid: Option<u32>,
    pub last_exit: Option<ExitInfo>,
    pub restarts: u32,
    /// Whether the current instance is running and has passed its readiness
    /// probe.
    pub ready: bool,
    /// Its current instance, if it has one.
    pub instance: Option<InstanceId>,
    /// Every instance of it there is, oldest first: the current one, and any
    /// still running or on their way down beside it.
    pub instances: Vec<InstanceStatus>,
}

/// A point-in-time view of the whole manager, returned by
/// [`crate::Manager::status`].
#[derive(Debug, Clone)]
pub struct StatusSnapshot {
    pub generation: u64,
    pub units: Vec<UnitStatus>,
    /// Total events dropped from the [`crate::SupervisorEvent`] stream since
    /// start, shed under backpressure. A non-zero value explains gaps in event
    /// `seq` numbers.
    pub dropped_events: u64,
    /// Lines of process output lost since start, to process log file errors
    /// or a full writer queue; see [`crate::process_logs`].
    pub dropped_log_lines: u64,
}
