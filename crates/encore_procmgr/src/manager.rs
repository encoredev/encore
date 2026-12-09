//! The manager actor and its public handle.
//!
//! All runtime state lives behind a single Tokio task (the [`Supervisor`]) that
//! processes [`ManagerCommand`]s one at a time. Serializing every operation
//! through one task is what makes the system tractable: there is no shared
//! mutable state and no locking, and a `start` can't interleave with a
//! `reload`. A [`Manager`] is just a cheap, cloneable sender to that task.
//!
//! A unit runs as [instances](crate::state::Instance): each start of it is
//! one, with its own state, process, probe and exit. What the actor does —
//! build, spawn, probe, stop — it does to an instance; what a caller asks of a
//! unit it carries out on the unit's instances. See
//! `docs/adr/0001-a-unit-runs-as-instances.md`.
//!
//! The actor holds only a *weak* reference to its own command channel, so the
//! task shuts down once the last [`Manager`] handle is dropped and every
//! supervised process has exited. It upgrades the weak sender when it needs to
//! talk to itself (scheduling a delayed restart, probing readiness) or hand a
//! sender to a process task.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use crate::error::ManagerError;
use crate::events::{
    EventSink, OutputStream, ProcessExitedEvent, SupervisorConfig, SupervisorEvent, UnitReadyEvent,
    UnitStateChanged,
};
use crate::executor::{Running, StartContext};
use crate::graph::{self, resolve_start_order, resolve_stop_order, validate_units};
use crate::process::{BuildOutcome, run_oneshot_command, spawn_build};
use crate::process_logs::{LogFiles, ProcessLogs, instance_log_name};
use crate::readiness;
use crate::reconcile::{ReloadReport, build_reload_plan};
use crate::state::{
    AfterStop, BuildHandle, ExitInfo, ExitReason, Instance, InstanceId, InstanceStatus,
    ManagerState, MeasuredProcess, StatusSnapshot, StopInFlight, UnitRuntime, UnitState,
    UnitStatus,
};
use crate::unit::{CommandSpec, Readiness, RestartPolicy, Unit, UnitName};

/// Channel capacity for the manager's command queue.
const COMMAND_QUEUE: usize = 128;

/// A cheap, cloneable handle to a running process manager. All methods are
/// async requests to the actor and resolve once it has applied them.
#[derive(Debug, Clone)]
pub struct Manager {
    tx: mpsc::Sender<ManagerCommand>,
    /// Where instance ids come from: shared with the actor, so that an id a
    /// caller takes up front is never one the actor gives another instance.
    instance_ids: Arc<AtomicU64>,
}

impl Manager {
    /// Spawn a manager actor seeded with `units` as the desired config (nothing
    /// is started yet) and return a handle to it. The actor runs until this
    /// handle (and all clones) are dropped and every process has exited.
    ///
    /// Process output goes to `process_logs`. Build steps' output is forwarded
    /// to the `tracing` log (stdout at `info`, stderr at `warn`), reassembled
    /// into lines. To consume the full event stream instead, use
    /// [`Manager::with_events`].
    pub fn new(units: BTreeMap<UnitName, Unit>, process_logs: ProcessLogs) -> Self {
        let (manager, events) = Self::spawn_actor(units, SupervisorConfig::new(process_logs));
        // Own the single receiver with an internal drain that logs build
        // output.
        tokio::spawn(drain_to_tracing(events));
        manager
    }

    /// Like [`Manager::new`], but hands back the unified [`SupervisorEvent`]
    /// stream (build output, state changes, exits) for the caller to consume,
    /// and lets the caller tune buffering/backpressure via `config`.
    ///
    /// The returned receiver is the *single* consumer of the stream; build
    /// output is no longer logged to `tracing`. The stream closes (yielding
    /// `None`) once the actor has shut down.
    pub fn with_events(
        units: BTreeMap<UnitName, Unit>,
        config: SupervisorConfig,
    ) -> (Self, mpsc::Receiver<SupervisorEvent>) {
        Self::spawn_actor(units, config)
    }

    /// Build the event sink + actor and spawn the actor task, returning the
    /// handle and the event receiver.
    fn spawn_actor(
        units: BTreeMap<UnitName, Unit>,
        config: SupervisorConfig,
    ) -> (Self, mpsc::Receiver<SupervisorEvent>) {
        let (tx, rx) = mpsc::channel(COMMAND_QUEUE);
        let (events, event_rx) = EventSink::new(config.event_buffer, config.output_backpressure);
        let instance_ids = Arc::new(AtomicU64::new(0));
        let supervisor = Supervisor {
            state: ManagerState::new(units),
            self_tx: tx.downgrade(),
            next_incarnation: 0,
            instance_ids: instance_ids.clone(),
            events,
            waiters: BTreeMap::new(),
            stop_waiters: BTreeMap::new(),
            stops: Vec::new(),
            stopped_early: BTreeSet::new(),
            withdrawals: BTreeMap::new(),
            process_logs: Arc::new(LogFiles::new(config.process_logs)),
        };
        tokio::spawn(supervisor.run(rx));
        (Manager { tx, instance_ids }, event_rx)
    }

    /// A new instance id, for [`start_instance`](Self::start_instance). Taken
    /// up front, so that a caller knows its instance before any event about it
    /// arrives. Never given out twice.
    ///
    /// Ids say how new an instance is: one taken later is the newer, whatever
    /// order the starts arrive in. Take the id when deciding on the instance —
    /// a start can be on its way for a while, beside others.
    pub fn instance_id(&self) -> InstanceId {
        next_instance_id(&self.instance_ids)
    }

    /// Start a unit and everything it requires, in dependency order.
    ///
    /// Resolves once the unit is [`Active`](UnitState::Active): built (if it has
    /// a build step), spawned, and — if it has a readiness probe — observed
    /// ready. A start joins the unit's current instance if it is up, so
    /// concurrent starts of the same unit share one build and one spawn;
    /// otherwise it starts a new instance. A unit that is
    /// [exclusive](Unit::exclusive) and has an instance on its way down is
    /// started once that instance is down.
    pub async fn start(&self, unit: impl Into<UnitName>) -> Result<(), ManagerError> {
        self.request(|reply| ManagerCommand::Start {
            unit: unit.into(),
            cause: None,
            reply,
        })
        .await?
    }

    /// Like [`start`](Self::start), recording why. If this call is what begins
    /// bringing the unit up, `cause` is reported with the instance's
    /// [`UnitStateChanged`](crate::UnitStateChanged) events until it is active;
    /// a call that joins a start already under way leaves the first cause in
    /// place. A dependency pulled in along the way is reported as needed by
    /// `unit`.
    pub async fn start_because(
        &self,
        unit: impl Into<UnitName>,
        cause: impl Into<String>,
    ) -> Result<(), ManagerError> {
        self.request(|reply| ManagerCommand::Start {
            unit: unit.into(),
            cause: Some(cause.into()),
            reply,
        })
        .await?
    }

    /// Start a new instance of `unit`, as `instance` (from
    /// [`instance_id`](Self::instance_id)), beside any it already has, after
    /// starting everything the unit requires. Resolves once the instance is
    /// active, as [`start`](Self::start) does; `cause` is reported as
    /// [`start_because`](Self::start_because) reports it.
    ///
    /// For a unit that is not [exclusive](Unit::exclusive): this is how a new
    /// definition is brought up beside the instance serving the old one. An
    /// exclusive unit refuses a second instance that is up
    /// ([`ManagerError::Exclusive`]), and starts this one once any instance on
    /// its way down is down. An id the manager never handed out is refused
    /// ([`ManagerError::UnknownInstance`]): it may be one it hands out later.
    ///
    /// The unit's newest instance is the one with the highest id (see
    /// [`instance_id`](Self::instance_id)), not the one started last: it is
    /// the unit's current instance while it is up, and the one that replaces
    /// the others when one of them ends.
    pub async fn start_instance(
        &self,
        unit: impl Into<UnitName>,
        instance: InstanceId,
        cause: Option<String>,
    ) -> Result<(), ManagerError> {
        self.request(|reply| ManagerCommand::StartInstance {
            unit: unit.into(),
            instance,
            cause,
            reply,
        })
        .await?
    }

    /// Stop a unit and everything that requires it, in reverse-dependency order:
    /// every instance of each.
    ///
    /// Resolves once they have all stopped. The manager does not wait with the
    /// caller: a process that ignores the request to terminate is only killed
    /// when its stop timeout runs out, and the manager goes on serving other
    /// commands meanwhile. A start of an exclusive unit that is on its way
    /// down is held until it is down, and then carried out.
    pub async fn stop(&self, unit: impl Into<UnitName>) -> Result<(), ManagerError> {
        self.begin_stop(unit).await?.finished().await
    }

    /// Begin stopping a unit and everything that requires it, without waiting
    /// for them to have stopped.
    ///
    /// Resolves as soon as the manager has been asked, which settles the
    /// order: whatever is asked of the manager after this returns — a
    /// [`start`](Self::start) of the same unit, say — is carried out after the
    /// stop has begun. The returned [`Stopping`] says when it has finished,
    /// for a caller that wants to know; dropping it changes nothing.
    pub async fn begin_stop(&self, unit: impl Into<UnitName>) -> Result<Stopping, ManagerError> {
        let (reply, done) = oneshot::channel();
        self.tx
            .send(ManagerCommand::Stop {
                unit: unit.into(),
                reply,
            })
            .await
            .map_err(|_| ManagerError::ManagerGone)?;
        Ok(Stopping {
            done,
            withdrawn: None,
        })
    }

    /// Stop one instance, and nothing else: not the unit's other instances,
    /// and not the units that require it, which another instance may serve.
    /// Resolves once it has stopped.
    pub async fn stop_instance(&self, instance: InstanceId) -> Result<(), ManagerError> {
        self.begin_stop_instance(instance).await?.finished().await
    }

    /// Like [`stop_instance`](Self::stop_instance), resolving as soon as the
    /// manager has been asked, as [`begin_stop`](Self::begin_stop) does.
    pub async fn begin_stop_instance(
        &self,
        instance: InstanceId,
    ) -> Result<Stopping, ManagerError> {
        let (reply, done) = oneshot::channel();
        let (withdrawn_tx, withdrawn) = oneshot::channel();
        self.tx
            .send(ManagerCommand::StopInstance {
                instance,
                reply,
                withdrawn: withdrawn_tx,
            })
            .await
            .map_err(|_| ManagerError::ManagerGone)?;
        Ok(Stopping {
            done,
            withdrawn: Some(withdrawn),
        })
    }

    /// Drop a unit from the configuration and wind its instances down in the
    /// background.
    ///
    /// Like [`begin_stop`](Self::begin_stop), this resolves as soon as the stop
    /// has *begun*, and the manager keeps serving other commands while the
    /// instances take their time. Unlike a stop, the unit is gone from the
    /// configuration at once — it can't be started again, and nothing can wait
    /// for it to finish — so this is for a unit that is being replaced, not
    /// restarted. Its instances' state changes are still reported on the
    /// event stream, and [`shutdown`](Self::shutdown) waits for them.
    pub async fn retire(&self, unit: impl Into<UnitName>) -> Result<(), ManagerError> {
        self.request(|reply| ManagerCommand::Retire {
            unit: unit.into(),
            reply,
        })
        .await?
    }

    /// Restart a unit (and any dependents that were running). An exclusive
    /// unit is stopped, then started; the new instance of one that is not
    /// starts while the old ones stop.
    pub async fn restart(&self, unit: impl Into<UnitName>) -> Result<(), ManagerError> {
        self.request(|reply| ManagerCommand::Restart {
            unit: unit.into(),
            reply,
        })
        .await?
    }

    /// Reload a unit's current instance in place via its `ExecReload`
    /// commands, falling back to a restart if it defines none.
    pub async fn reload(&self, unit: impl Into<UnitName>) -> Result<(), ManagerError> {
        self.request(|reply| ManagerCommand::Reload {
            unit: unit.into(),
            reply,
        })
        .await?
    }

    /// Replace the desired config and reconcile the runtime towards it,
    /// returning a report of what changed. Validation failures leave the old
    /// config in place.
    pub async fn reload_config(
        &self,
        units: BTreeMap<UnitName, Unit>,
    ) -> Result<ReloadReport, ManagerError> {
        self.request(|reply| ManagerCommand::ReloadConfig {
            new_units: units,
            reply,
        })
        .await?
    }

    /// A point-in-time snapshot of every unit's status.
    pub async fn status(&self) -> Result<StatusSnapshot, ManagerError> {
        self.request(|reply| ManagerCommand::GetStatus { reply })
            .await
    }

    /// The running launches with an OS PID and a telemetry identity. Does not
    /// include build steps or processless units.
    pub async fn measured_processes(&self) -> Result<Vec<MeasuredProcess>, ManagerError> {
        self.request(|reply| ManagerCommand::GetMeasuredProcesses { reply })
            .await
    }

    /// Stop every running instance, in reverse-dependency order of their
    /// units. Leaves the actor running so units can be started again.
    pub async fn shutdown(&self) -> Result<(), ManagerError> {
        self.request(|reply| ManagerCommand::StopAll { reply })
            .await
    }

    /// Waits, up to `timeout`, for the stopped processes' output to be in
    /// their process log files: the pipes read to their ends, then what was
    /// read written. Lines still unwritten then count in
    /// [`StatusSnapshot::dropped_log_lines`]. For the way out, once every
    /// unit has stopped.
    pub async fn drain_logs(&self, timeout: Duration) -> Result<(), ManagerError> {
        self.request(|reply| ManagerCommand::DrainLogs { timeout, reply })
            .await
    }

    /// Send a command carrying a reply channel and await its response, mapping a
    /// dead actor to [`ManagerError::ManagerGone`].
    async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<T>) -> ManagerCommand,
    ) -> Result<T, ManagerError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(make(reply))
            .await
            .map_err(|_| ManagerError::ManagerGone)?;
        rx.await.map_err(|_| ManagerError::ManagerGone)
    }
}

/// The next id from `ids`, shared by the handles and the actor.
fn next_instance_id(ids: &AtomicU64) -> InstanceId {
    InstanceId(ids.fetch_add(1, Ordering::Relaxed) + 1)
}

/// A stop that has begun. See [`Manager::begin_stop`].
#[derive(Debug)]
pub struct Stopping {
    done: oneshot::Receiver<Result<(), ManagerError>>,
    /// For an instance's stop: told when the instance turns out never to
    /// run.
    withdrawn: Option<oneshot::Receiver<bool>>,
}

impl Stopping {
    /// Resolves once what was stopped has stopped.
    pub async fn finished(self) -> Result<(), ManagerError> {
        self.done.await.map_err(|_| ManagerError::ManagerGone)?
    }

    /// For the stop of one instance
    /// ([`begin_stop_instance`](Manager::begin_stop_instance)) whose start
    /// had not arrived when the manager took the stop up: resolves `true`
    /// once that start has arrived and been refused. The instance never ran,
    /// and no event is, or ever will be, emitted about it.
    ///
    /// `false` at once for an instance that had started, for an id never
    /// handed out, and for any other stop. Never resolves for an instance
    /// the manager had already forgotten, which is not started again.
    pub async fn withdrawn(&mut self) -> bool {
        match self.withdrawn.take() {
            Some(withdrawn) => withdrawn.await.unwrap_or(false),
            None => false,
        }
    }
}

/// A request to the manager actor.
///
/// Most variants are produced by [`Manager`]'s methods and carry a `reply`
/// channel. [`ManagerCommand::ProcessExited`],
/// [`ManagerCommand::RestartTick`], [`ManagerCommand::ReadinessResult`],
/// [`ManagerCommand::Stopped`] and `BuildFinished` are internal: sent by
/// a process supervision task, the delayed-restart timer, a readiness probe,
/// a stop running off the actor and a build step respectively.
pub enum ManagerCommand {
    Start {
        unit: UnitName,
        /// Why the unit is being started, if the caller said.
        cause: Option<String>,
        reply: oneshot::Sender<Result<(), ManagerError>>,
    },
    StartInstance {
        unit: UnitName,
        instance: InstanceId,
        cause: Option<String>,
        reply: oneshot::Sender<Result<(), ManagerError>>,
    },
    Stop {
        unit: UnitName,
        reply: oneshot::Sender<Result<(), ManagerError>>,
    },
    StopInstance {
        instance: InstanceId,
        reply: oneshot::Sender<Result<(), ManagerError>>,
        /// Told `true` if the instance turns out never to run: see
        /// [`Stopping::withdrawn`].
        withdrawn: oneshot::Sender<bool>,
    },
    Retire {
        unit: UnitName,
        reply: oneshot::Sender<Result<(), ManagerError>>,
    },
    Restart {
        unit: UnitName,
        reply: oneshot::Sender<Result<(), ManagerError>>,
    },
    Reload {
        unit: UnitName,
        reply: oneshot::Sender<Result<(), ManagerError>>,
    },
    ReloadConfig {
        new_units: BTreeMap<UnitName, Unit>,
        reply: oneshot::Sender<Result<ReloadReport, ManagerError>>,
    },
    StopAll {
        reply: oneshot::Sender<()>,
    },
    DrainLogs {
        timeout: Duration,
        reply: oneshot::Sender<()>,
    },
    GetStatus {
        reply: oneshot::Sender<StatusSnapshot>,
    },
    GetMeasuredProcesses {
        reply: oneshot::Sender<Vec<MeasuredProcess>>,
    },
    /// A supervised process exited on its own. `incarnation` identifies which
    /// spawn it was, so stale reports are discarded.
    ProcessExited {
        instance: InstanceId,
        incarnation: u64,
        exit: ExitInfo,
    },
    /// A scheduled automatic restart's delay has elapsed.
    RestartTick {
        instance: InstanceId,
    },
    /// A started instance's readiness probe finished. `incarnation`
    /// identifies which spawn it probed, so results for a superseded one are
    /// discarded.
    ReadinessResult {
        instance: InstanceId,
        incarnation: u64,
        ready: bool,
    },
    /// A stop running off the actor has finished with this instance.
    /// `incarnation` identifies the stop, so a report of one that something
    /// has already waited out is discarded.
    #[doc(hidden)]
    Stopped {
        instance: InstanceId,
        incarnation: u64,
    },
    /// An instance's build step ended on its own. `incarnation` identifies
    /// which build it was, so a report from a superseded one is discarded.
    #[doc(hidden)]
    BuildFinished {
        instance: InstanceId,
        incarnation: u64,
        outcome: BuildOutcome,
    },
}

/// One unit for a start to bring up.
#[derive(Clone)]
struct Bring {
    unit: UnitName,
    /// The unit it is brought up on behalf of: itself, unless it is pulled in
    /// as a dependency.
    on_behalf_of: UnitName,
    /// The instance to bring up: a given one, or (`None`) the unit's current
    /// one if that is up, and a new one if not.
    instance: Option<InstanceId>,
    /// Why, for an instance this starts.
    cause: Option<Arc<str>>,
}

/// A start that is being carried out: the units still to bring up, in order,
/// and who to tell once they all are.
///
/// A start is driven as far as it can go at once ([`Supervisor::advance`]). When
/// it reaches an instance that is building or waiting on its readiness probe it
/// is parked under that instance, and picked up again when the instance
/// becomes active (or failed when it does). Parking rather than awaiting is what
/// keeps the actor serving other commands during a long build.
struct PendingStart {
    remaining: VecDeque<Bring>,
    /// Where the outcome goes. `None` for a start nobody is waiting on (an
    /// automatic restart), whose failure is logged instead.
    reply: Option<oneshot::Sender<Result<(), ManagerError>>>,
}

/// Whether bringing a unit up finished or is waiting on a background phase.
enum Step {
    /// The instance is active.
    Done,
    /// The instance is building or being probed; a report will follow.
    Waiting(InstanceId),
    /// The unit is exclusive and has an instance on its way down; it can be
    /// brought up once that is down.
    Stopping,
}

/// A stop that something is waiting on: the instances still on their way
/// down, and what happens once they all are.
struct PendingStop {
    remaining: BTreeSet<InstanceId>,
    then: StopThen,
}

/// What follows a stop.
enum StopThen {
    /// Tell whoever asked.
    Reply(oneshot::Sender<Result<(), ManagerError>>),
    /// Bring units back up: the second half of a restart.
    Start(PendingStart),
    /// Nothing: nobody asked. A unit going down with the one it is bound to.
    Nothing,
}

/// One instance's part of a stop, for the task that carries the stop out.
struct StopWork {
    instance: InstanceId,
    /// The definition it was started from: its stop hooks and its stop
    /// timeout are the ones it runs under.
    definition: Unit,
    /// Where its stop hooks' output goes.
    log_name: UnitName,
    /// What is running. `None` for an instance caught before it had spawned.
    running: Option<Running>,
    incarnation: u64,
    /// Where its exit goes.
    done: oneshot::Sender<Option<ExitInfo>>,
}

/// Why an in-flight start failed, in a form that can be turned into an error
/// for each of the starts parked on it.
enum StartFailure {
    Build { program: String, code: i32 },
    NotReady,
    Exited(Option<i32>),
    Aborted,
    Other(String),
}

impl StartFailure {
    /// The failure of a start whose instance ended with `exit` before it was
    /// ready.
    fn from_exit(exit: &ExitInfo) -> Self {
        match exit.reason {
            ExitReason::NotReady => StartFailure::NotReady,
            _ => StartFailure::Exited(exit.code),
        }
    }

    fn to_error(&self, unit: &UnitName) -> ManagerError {
        let unit = unit.clone();
        match self {
            StartFailure::Build { program, code } => ManagerError::BuildFailed {
                unit,
                program: program.clone(),
                code: *code,
            },
            StartFailure::NotReady => ManagerError::NotReady { unit },
            StartFailure::Exited(code) => ManagerError::ExitedBeforeReady { unit, code: *code },
            StartFailure::Aborted => ManagerError::Aborted { unit },
            StartFailure::Other(detail) => ManagerError::StartFailed {
                unit,
                detail: detail.clone(),
            },
        }
    }
}

/// The actor: sole owner of [`ManagerState`]. Not `Clone` — exactly one exists,
/// inside the spawned task.
struct Supervisor {
    state: ManagerState,
    /// A weak handle to our own command channel; see the module docs.
    self_tx: mpsc::WeakSender<ManagerCommand>,
    /// Monotonic counter handing each spawn, build and stop a unique
    /// incarnation id.
    next_incarnation: u64,
    /// Where instance ids come from, shared with every [`Manager`] handle.
    instance_ids: Arc<AtomicU64>,
    /// The strong producer end of the unified event stream. Pipe readers hold
    /// weak clones, so the stream closes once this (the actor) is gone.
    events: EventSink,
    /// Starts parked on an instance that is building or being probed, keyed
    /// by that instance. See [`PendingStart`].
    waiters: BTreeMap<InstanceId, Vec<PendingStart>>,
    /// Starts parked on an exclusive unit that has an instance on its way
    /// down, keyed by that unit. Each is picked up again, from that unit, once
    /// no instance of it is stopping.
    stop_waiters: BTreeMap<UnitName, Vec<PendingStart>>,
    /// The stops in flight that something is waiting on.
    stops: Vec<PendingStop>,
    /// Instance ids handed out and stopped before their start arrived: the
    /// start is refused when it does. See
    /// [`begin_stop_instance`](Self::begin_stop_instance).
    stopped_early: BTreeSet<InstanceId>,
    /// Who waits to hear that an instance stopped early never ran: see
    /// [`Stopping::withdrawn`].
    withdrawals: BTreeMap<InstanceId, oneshot::Sender<bool>>,
    /// Where process output goes. Shared with the stops that run off the
    /// actor.
    process_logs: Arc<LogFiles>,
}

impl Supervisor {
    /// The actor loop. Returns when the command channel closes (all [`Manager`]
    /// handles dropped and no process task still holds a sender).
    async fn run(mut self, mut rx: mpsc::Receiver<ManagerCommand>) {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                ManagerCommand::Start { unit, cause, reply } => {
                    self.reset_restarts(&unit);
                    self.start_unit_because(&unit, None, cause, Some(reply))
                        .await;
                }
                ManagerCommand::StartInstance {
                    unit,
                    instance,
                    cause,
                    reply,
                } => {
                    if self.stopped_early.remove(&instance) {
                        let _ = reply.send(Err(ManagerError::Aborted { unit }));
                        if let Some(withdrawn) = self.withdrawals.remove(&instance) {
                            let _ = withdrawn.send(true);
                        }
                        continue;
                    }
                    self.reset_restarts(&unit);
                    self.start_unit_because(&unit, Some(instance), cause, Some(reply))
                        .await;
                }
                ManagerCommand::Stop { unit, reply } => {
                    self.begin_stop(&unit, StopThen::Reply(reply)).await;
                }
                ManagerCommand::StopInstance {
                    instance,
                    reply,
                    withdrawn,
                } => {
                    let started = self.state.instances.contains_key(&instance);
                    self.begin_stop_instance(instance, StopThen::Reply(reply))
                        .await;
                    // One whose start has yet to come is told when it comes,
                    // and is refused.
                    if !started && self.stopped_early.contains(&instance) {
                        self.withdrawals.insert(instance, withdrawn);
                    } else {
                        let _ = withdrawn.send(false);
                    }
                }
                ManagerCommand::Retire { unit, reply } => {
                    let result = self.retire_unit(&unit).await;
                    let _ = reply.send(result);
                }
                ManagerCommand::Restart { unit, reply } => {
                    self.reset_restarts(&unit);
                    self.restart_unit(&unit, Some(reply)).await;
                }
                ManagerCommand::Reload { unit, reply } => {
                    self.reload_unit(&unit, Some(reply)).await;
                }
                ManagerCommand::ReloadConfig { new_units, reply } => {
                    let _ = reply.send(self.reload_config(new_units).await);
                }
                ManagerCommand::StopAll { reply } => {
                    self.stop_all().await;
                    let _ = reply.send(());
                }
                ManagerCommand::DrainLogs { timeout, reply } => {
                    self.process_logs.drain(timeout).await;
                    let _ = reply.send(());
                }
                ManagerCommand::GetStatus { reply } => {
                    let _ = reply.send(self.snapshot());
                }
                ManagerCommand::GetMeasuredProcesses { reply } => {
                    let processes = self.state.instances.values().filter_map(|instance| {
                        let process = instance.process.as_ref()?;
                        Some(MeasuredProcess {
                            unit: instance.unit.clone(),
                            instance: instance.id,
                            pid: process.pid?,
                            service_instance_id: process.service_instance_id.clone()?,
                        })
                    });
                    let _ = reply.send(processes.collect());
                }
                ManagerCommand::ProcessExited {
                    instance,
                    incarnation,
                    exit,
                } => {
                    self.handle_process_exit(instance, incarnation, exit).await;
                }
                ManagerCommand::RestartTick { instance } => {
                    self.handle_restart_tick(instance).await;
                }
                ManagerCommand::ReadinessResult {
                    instance,
                    incarnation,
                    ready,
                } => {
                    self.handle_readiness_result(instance, incarnation, ready)
                        .await;
                }
                ManagerCommand::Stopped {
                    instance,
                    incarnation,
                } => {
                    self.handle_stopped(instance, incarnation).await;
                }
                ManagerCommand::BuildFinished {
                    instance,
                    incarnation,
                    outcome,
                } => {
                    self.handle_build_finished(instance, incarnation, outcome)
                        .await;
                }
            }
        }
    }

    // ---- starting -------------------------------------------------------

    /// Start `name` after starting everything it requires, in order, replying on
    /// `reply` once it is active or the start has failed. A failure to start a
    /// required dependency aborts the whole operation.
    async fn start_unit(
        &mut self,
        name: &UnitName,
        reply: Option<oneshot::Sender<Result<(), ManagerError>>>,
    ) {
        self.start_unit_because(name, None, None, reply).await;
    }

    /// [`start_unit`](Self::start_unit), as `instance` if given, recording
    /// `cause` as why each instance it begins is starting.
    async fn start_unit_because(
        &mut self,
        name: &UnitName,
        instance: Option<InstanceId>,
        cause: Option<String>,
        reply: Option<oneshot::Sender<Result<(), ManagerError>>>,
    ) {
        let remaining = match self.start_queue(name, instance, cause.as_deref()) {
            Ok(remaining) => remaining,
            Err(err) => return finish(reply, Err(err)),
        };
        self.advance(PendingStart { remaining, reply }).await;
    }

    /// The units to bring up to start `name`, in dependency order, each started
    /// on behalf of `name`: `name` itself as `instance` if given.
    fn start_queue(
        &self,
        name: &UnitName,
        instance: Option<InstanceId>,
        cause: Option<&str>,
    ) -> Result<VecDeque<Bring>, ManagerError> {
        Ok(resolve_start_order(&self.state.units, name)?
            .into_iter()
            .map(|unit| {
                let target = &unit == name;
                let cause = cause.map(|cause| -> Arc<str> {
                    if target {
                        cause.into()
                    } else {
                        format!("needed by {name}").into()
                    }
                });
                Bring {
                    instance: if target { instance } else { None },
                    on_behalf_of: name.clone(),
                    cause,
                    unit,
                }
            })
            .collect())
    }

    /// Drive a start as far as it can go: bring up each remaining unit in turn,
    /// parking the start under the first one that has to wait on a background
    /// phase. Replies once the queue is empty or a unit fails.
    async fn advance(&mut self, mut pending: PendingStart) {
        while let Some(bring) = pending.remaining.front().cloned() {
            match self.begin_activation(&bring).await {
                Ok(Step::Done) => {
                    pending.remaining.pop_front();
                }
                Ok(Step::Waiting(instance)) => {
                    self.waiters.entry(instance).or_default().push(pending);
                    return;
                }
                Ok(Step::Stopping) => {
                    self.stop_waiters
                        .entry(bring.unit)
                        .or_default()
                        .push(pending);
                    return;
                }
                Err(source) => {
                    finish(
                        pending.reply,
                        Err(blame(bring.unit, bring.on_behalf_of, source)),
                    );
                    return;
                }
            }
        }
        finish(pending.reply, Ok(()));
    }

    /// Bring one unit up: join the instance asked for, or the unit's current
    /// one if it is up, or start a new instance. A new instance runs its build
    /// step if it has one, and is otherwise spawned. An exclusive unit with an
    /// instance on its way down is not started yet: the start waits for it to
    /// be down, so the two never run side by side.
    async fn begin_activation(&mut self, bring: &Bring) -> Result<Step, ManagerError> {
        let name = &bring.unit;
        let existing = match bring.instance {
            Some(id) => match self.state.instances.get(&id) {
                Some(instance) if &instance.unit != name => {
                    return Err(ManagerError::InstanceOfAnotherUnit {
                        instance: id,
                        unit: instance.unit.clone(),
                    });
                }
                Some(_) => Some(id),
                // One the manager never handed out could be one it hands out
                // later, to another start.
                None if !self.issued(id) => return Err(ManagerError::UnknownInstance(id)),
                None => None,
            },
            None => self
                .state
                .current(name)
                .filter(|id| self.state.instances[id].state.is_up()),
        };
        if let Some(id) = existing {
            return self.join(id).await;
        }

        let definition = self
            .state
            .units
            .get(name)
            .cloned()
            .ok_or_else(|| ManagerError::UnknownUnit(name.clone()))?;
        if definition.exclusive {
            if self.has_up(name) {
                return Err(ManagerError::Exclusive { unit: name.clone() });
            }
            if self.has_stopping(name) {
                return Ok(Step::Stopping);
            }
        }
        let id = bring.instance.unwrap_or_else(|| self.new_instance_id());
        // An exclusive unit's instances follow one another, and share a file;
        // overlapping ones each write their own.
        let log_name = if definition.exclusive {
            name.clone()
        } else {
            instance_log_name(name, id)
        };
        let mut instance = Instance::new(id, definition, self.state.generation, log_name);
        instance.cause = bring.cause.clone();
        self.state.instances.insert(id, instance);
        // The one it replaces as the unit's current instance, if down, is not
        // needed any more.
        self.tidy(name);
        self.activate(id).await
    }

    /// Join an instance that exists: wait for it if it is on its way up, or
    /// carry out an automatic restart it is waiting for now.
    async fn join(&mut self, id: InstanceId) -> Result<Step, ManagerError> {
        let instance = &self.state.instances[&id];
        if instance.awaits_restart() {
            return self.activate(id).await;
        }
        if instance.build.is_some() || instance.probe.is_some() {
            return Ok(Step::Waiting(id));
        }
        if instance.process.is_some() && instance.stopping.is_none() {
            return Ok(Step::Done);
        }
        // On its way down, or down: this instance will not come up.
        Err(ManagerError::Aborted {
            unit: instance.unit.clone(),
        })
    }

    /// Bring a new instance (or one awaiting its automatic restart) up: run
    /// its build step if it has one, and spawn it otherwise.
    async fn activate(&mut self, id: InstanceId) -> Result<Step, ManagerError> {
        let definition = self.state.instances[&id].definition.clone();
        // The commands ahead of the build step, then the step itself.
        let steps: Vec<CommandSpec> = definition
            .exec_build_pre
            .iter()
            .chain(definition.exec_build.as_ref())
            .cloned()
            .collect();
        if steps.is_empty() {
            return self.spawn_instance(id, &definition).await;
        }

        self.set_state(id, UnitState::Building);
        let incarnation = self.next_incarnation();
        let generation = self.state.generation;
        let manager_tx = self.manager_tx().ok_or(ManagerError::ManagerGone)?;
        match spawn_build(
            &definition,
            steps,
            id,
            incarnation,
            generation,
            &self.events,
            manager_tx,
        ) {
            Ok((cancel, pid)) => {
                let instance = self.instance_mut(id);
                instance.generation = generation;
                instance.build = Some(BuildHandle {
                    incarnation,
                    cancel,
                    pid,
                });
                Ok(Step::Waiting(id))
            }
            Err(err) => {
                self.mark_failed(id, ExitReason::BuildFailed, None);
                Err(err)
            }
        }
    }

    /// Spawn an instance whose build (if any) is done: run `ExecStartPre` and
    /// start it via its executor. With a readiness probe it then stays
    /// `Starting` until the probe reports; without one it is active at once.
    async fn spawn_instance(&mut self, id: InstanceId, unit: &Unit) -> Result<Step, ManagerError> {
        self.set_state(id, UnitState::Starting);
        let log_name = self.state.instances[&id].log_name.clone();

        for cmd in &unit.exec_start_pre {
            if let Err(e) = run_oneshot_command(unit, cmd, &self.process_logs, &log_name).await {
                self.mark_failed(id, ExitReason::StartFailed, None);
                return Err(e);
            }
        }

        // What was kept for the unit until it starts is let go of now, its
        // address included: the check below is for anything else serving
        // there.
        unit.exec.prepare().await;

        // Its probe would pass on whatever already serves where the unit is
        // to, whether the unit ever does or not.
        if let Some(readiness) = unit.readiness.as_ref().filter(|r| r.owned)
            && readiness::serving(&readiness.probe).await
        {
            self.mark_failed(id, ExitReason::StartFailed, None);
            return Err(ManagerError::AddressTaken {
                unit: unit.name.clone(),
                target: readiness.probe.target(),
            });
        }

        let incarnation = self.next_incarnation();
        let generation = self.state.generation;
        let manager_tx = self.manager_tx().ok_or(ManagerError::ManagerGone)?;
        let cx = StartContext {
            unit,
            instance: id,
            incarnation,
            generation,
            process_logs: &self.process_logs,
            log_name: &log_name,
            manager_tx: manager_tx.clone(),
        };
        let running = match unit.exec.start(cx).await {
            Ok(running) => running,
            Err(source) => {
                self.mark_failed(id, ExitReason::StartFailed, None);
                return Err(ManagerError::ExecFailed {
                    unit: unit.name.clone(),
                    source,
                });
            }
        };

        // Record the running handle under the current generation.
        {
            let instance = self.instance_mut(id);
            instance.generation = generation;
            instance.process = Some(running);
        }

        match unit.readiness.clone() {
            Some(readiness) => {
                self.watch_readiness(id, readiness, incarnation, manager_tx);
                Ok(Step::Waiting(id))
            }
            None => self.finish_activation(id, unit).await,
        }
    }

    /// Announce a spawned (and, if probed, ready) instance `Active` through
    /// `set_state` so a `UnitStateChanged` is emitted, run `ExecStartPost`, then
    /// mark it ready.
    async fn finish_activation(
        &mut self,
        id: InstanceId,
        unit: &Unit,
    ) -> Result<Step, ManagerError> {
        self.set_state(id, UnitState::Active);
        let log_name = self.state.instances[&id].log_name.clone();

        for cmd in &unit.exec_start_post {
            if let Err(e) = run_oneshot_command(unit, cmd, &self.process_logs, &log_name).await {
                // The instance started but a post-hook failed; tear it back down.
                self.shutdown_with(id).await;
                self.mark_failed(id, ExitReason::StartFailed, None);
                return Err(e);
            }
        }

        self.mark_ready(id);
        Ok(Step::Done)
    }

    /// An instance's build step ended: on success spawn it, on failure fail it
    /// and every start parked on it.
    async fn handle_build_finished(
        &mut self,
        id: InstanceId,
        incarnation: u64,
        outcome: BuildOutcome,
    ) {
        // Discard a report from a build that was cancelled or superseded.
        let current = self
            .state
            .instances
            .get(&id)
            .and_then(|instance| instance.build.as_ref())
            .is_some_and(|b| b.incarnation == incarnation);
        if !current {
            return;
        }
        let instance = self.instance_mut(id);
        instance.build = None;
        let unit = instance.definition.clone();

        match outcome {
            BuildOutcome::Succeeded => match self.spawn_instance(id, &unit).await {
                Ok(Step::Done) => self.resume_waiters(id).await,
                Ok(Step::Waiting(_) | Step::Stopping) => {}
                Err(err) => self.fail_waiters(id, StartFailure::Other(err.to_string())),
            },
            BuildOutcome::Failed { program, code } => {
                self.mark_failed(id, ExitReason::BuildFailed, Some(code));
                self.fail_waiters(id, StartFailure::Build { program, code });
            }
        }
    }

    /// `id` became active: pick each start parked on it back up.
    async fn resume_waiters(&mut self, id: InstanceId) {
        for mut pending in self.waiters.remove(&id).unwrap_or_default() {
            // The unit it was parked on is the head of its queue.
            pending.remaining.pop_front();
            self.advance(pending).await;
        }
    }

    /// `id` failed to come up: fail each start parked on it.
    fn fail_waiters(&mut self, id: InstanceId, failure: StartFailure) {
        for pending in self.waiters.remove(&id).unwrap_or_default() {
            let Some(bring) = pending.remaining.front().cloned() else {
                finish(pending.reply, Ok(()));
                continue;
            };
            let err = blame(
                bring.unit.clone(),
                bring.on_behalf_of,
                failure.to_error(&bring.unit),
            );
            finish(pending.reply, Err(err));
        }
    }

    /// Probe an instance that was just spawned, off the actor, which hears the
    /// verdict as a [`ManagerCommand::ReadinessResult`].
    fn watch_readiness(
        &mut self,
        id: InstanceId,
        readiness: Readiness,
        incarnation: u64,
        manager_tx: mpsc::Sender<ManagerCommand>,
    ) {
        let probe = tokio::spawn(async move {
            let ready = readiness::wait_until_ready(&readiness).await;
            let _ = manager_tx
                .send(ManagerCommand::ReadinessResult {
                    instance: id,
                    incarnation,
                    ready,
                })
                .await;
        });
        self.instance_mut(id).probe = Some(probe.abort_handle());
    }

    /// Record a probe's verdict. An instance that passed becomes active, and
    /// the starts parked on it carry on. One that failed its probe is stopped,
    /// and once it has, its restart policy applies as for a failed process;
    /// the starts parked on it fail when the manager gives up on it.
    ///
    /// The stop runs off the actor, as long as the stop timeout allows, and
    /// reports back with [`ManagerCommand::Stopped`]. The instance is
    /// `Stopping` meanwhile.
    async fn handle_readiness_result(&mut self, id: InstanceId, incarnation: u64, ready: bool) {
        if !self.is_current_process(id, incarnation) {
            return;
        }
        let instance = self.instance_mut(id);
        instance.probe = None;
        let unit = instance.definition.clone();
        if ready {
            match self.finish_activation(id, &unit).await {
                Ok(_) => self.resume_waiters(id).await,
                Err(err) => self.fail_waiters(id, StartFailure::Other(err.to_string())),
            }
            return;
        }

        tracing::warn!(
            unit = %unit.name,
            instance = %id,
            "not ready within {:?}; stopping it",
            unit.readiness
                .as_ref()
                .and_then(|r| r.timeout)
                .unwrap_or_default()
        );
        self.set_state(id, UnitState::Stopping);
        let Some(running) = self.instance_mut(id).take_process() else {
            return; // `is_current_process` saw it running
        };
        let (done, exit) = oneshot::channel();
        let tx = self.manager_tx();
        tokio::spawn(async move {
            let stopped = (running.stop)(unit.stop_timeout).await;
            let _ = done.send(stopped.map(|exit| ExitInfo {
                reason: ExitReason::NotReady,
                ..exit
            }));
            if let Some(tx) = tx {
                let _ = tx
                    .send(ManagerCommand::Stopped {
                        instance: id,
                        incarnation,
                    })
                    .await;
            }
        });
        self.instance_mut(id).stopping = Some(StopInFlight {
            incarnation,
            exit,
            then: AfterStop::RestartPolicy,
        });
    }

    /// A stop running off the actor has finished with `id`: see it through,
    /// unless something has already waited it out.
    async fn handle_stopped(&mut self, id: InstanceId, incarnation: u64) {
        let current = self
            .state
            .instances
            .get(&id)
            .and_then(|instance| instance.stopping.as_ref())
            .is_some_and(|stop| stop.incarnation == incarnation);
        if !current {
            return;
        }
        let Some((exit, then)) = self.wait_out_stop(id).await else {
            return;
        };
        let name = self.state.instances[&id].unit.clone();
        // A start is waiting for the unit to be down: it takes over from here,
        // whatever the instance was stopped for.
        let taken_over = self.stop_waiters.contains_key(&name);
        match then {
            AfterStop::RestartPolicy if !taken_over => {
                // A processless unit reports no exit of its own.
                let exit = exit.unwrap_or(ExitInfo {
                    code: None,
                    reason: ExitReason::NotReady,
                    at: SystemTime::now(),
                });
                self.instance_mut(id).last_exit = Some(exit.clone());
                self.apply_restart_policy(id, &exit).await;
            }
            _ => self.set_state(id, UnitState::Inactive),
        }
        self.stop_settled(id).await;
    }

    /// Wait for the stop of `id` that is in flight, if one is, and record the
    /// exit it reports. Returns that exit and what the stop was to be followed
    /// by, or `None` with nothing in flight.
    ///
    /// A stop reports its exit before it tells the actor, so once the actor has
    /// been told this does not wait at all. Called before that — by something
    /// that cannot go on until the instance is down — it waits as long as the
    /// stop takes.
    async fn wait_out_stop(&mut self, id: InstanceId) -> Option<(Option<ExitInfo>, AfterStop)> {
        let stop = self.state.instances.get_mut(&id)?.stopping.take()?;
        let exit = stop.exit.await.ok().flatten();
        if let Some(exit) = &exit {
            self.instance_mut(id).last_exit = Some(exit.clone());
            self.emit_process_exited(id, exit);
        }
        Some((exit, stop.then))
    }

    /// `id` has finished stopping: tell the stops that were waiting on it, pick
    /// up the starts parked on its unit once none of its instances is stopping,
    /// and forget it if it is no longer needed.
    async fn stop_settled(&mut self, id: InstanceId) {
        let Some(name) = self.state.instances.get(&id).map(|i| i.unit.clone()) else {
            return;
        };
        let mut finished = Vec::new();
        let mut i = 0;
        while i < self.stops.len() {
            self.stops[i].remaining.remove(&id);
            if self.stops[i].remaining.is_empty() {
                finished.push(self.stops.swap_remove(i).then);
            } else {
                i += 1;
            }
        }
        for then in finished {
            self.conclude(then, Ok(())).await;
        }
        if !self.has_stopping(&name) {
            for pending in self.stop_waiters.remove(&name).unwrap_or_default() {
                // The unit it was parked on is still the head of its queue: it
                // is what the start begins with. Boxed to break the async-fn
                // cycle.
                Box::pin(self.advance(pending)).await;
            }
        }
        self.tidy(&name);
    }

    /// Carry out what follows a stop that has finished, or has failed to begin.
    async fn conclude(&mut self, then: StopThen, result: Result<(), ManagerError>) {
        match then {
            StopThen::Reply(reply) => {
                let _ = reply.send(result);
            }
            StopThen::Start(pending) => match result {
                // Boxed to break the async-fn cycle.
                Ok(()) => Box::pin(self.advance(pending)).await,
                Err(err) => finish(pending.reply, Err(err)),
            },
            StopThen::Nothing => {}
        }
    }

    // ---- stopping -------------------------------------------------------

    /// Begin stopping `name` and everything that requires it, dependents
    /// first — every instance of each — and carry on with `then` once they
    /// have all stopped.
    async fn begin_stop(&mut self, name: &UnitName, then: StopThen) {
        if !self.state.units.contains_key(name) {
            let unknown = ManagerError::UnknownUnit(name.clone());
            return self.conclude(then, Err(unknown)).await;
        }
        let mut order = resolve_stop_order(&self.state.units, name);
        self.with_bound(&mut order);
        self.begin_stops(order, then).await;
    }

    /// Begin stopping one instance, and carry on with `then` once it has
    /// stopped. Its unit's other instances, and the units that require it, are
    /// left as they are.
    async fn begin_stop_instance(&mut self, id: InstanceId, then: StopThen) {
        if !self.state.instances.contains_key(&id) {
            // One handed out whose start has not arrived yet, as when its
            // caller starts it off-task: it is stopped before it ran, and the
            // start, once it comes, is refused. Otherwise it would run with
            // nobody left to stop it.
            if self.issued(id) {
                self.stopped_early.insert(id);
                return self.conclude(then, Ok(())).await;
            }
            return self
                .conclude(then, Err(ManagerError::UnknownInstance(id)))
                .await;
        }
        // Whoever waited for it to come up is told it will not.
        self.fail_waiters(id, StartFailure::Aborted);
        self.stop_instances(vec![id], then).await;
    }

    /// Extend `order` with the units bound to each unit in it, and those bound
    /// to them, each placed right after the unit it is bound to: it goes down
    /// once that unit has.
    fn with_bound(&self, order: &mut Vec<UnitName>) {
        let mut i = 0;
        while i < order.len() {
            let bound: Vec<UnitName> = self
                .state
                .units
                .iter()
                .filter(|(name, unit)| {
                    unit.dependencies.binds_to.contains(&order[i]) && !order.contains(name)
                })
                .map(|(name, _)| name.clone())
                .collect();
            for (offset, unit) in bound.into_iter().enumerate() {
                order.insert(i + 1 + offset, unit);
            }
            i += 1;
        }
    }

    /// Begin stopping the units in `order`, one after the other in that order —
    /// each unit's instances, oldest first — and carry on with `then` once they
    /// have all stopped.
    async fn begin_stops(&mut self, order: Vec<UnitName>, then: StopThen) {
        let restarting = matches!(then, StopThen::Start(_));
        let mut ids = Vec::new();
        for name in order {
            // Nothing that was going to bring it up may now, and it is not to
            // come back on its own.
            self.abort_starts(&name);
            if !restarting {
                self.abort_restarts(&name);
            }
            self.reset_restarts(&name);
            ids.extend(
                self.state
                    .instances_of(&name)
                    .filter(|instance| instance.is_live())
                    .map(|instance| instance.id),
            );
        }
        self.stop_instances(ids, then).await;
    }

    /// Begin stopping the instances `ids`, one after the other in that order,
    /// and carry on with `then` once they have all stopped.
    ///
    /// Each is marked stopping and has its process taken from it here, at
    /// once, so that from the actor's point of view it is already on its way
    /// down. The stopping itself — the stop hooks, the request to terminate,
    /// the wait of up to the stop timeout — is a task of its own, which tells
    /// the actor as each instance is done ([`ManagerCommand::Stopped`]). The
    /// actor is free meanwhile.
    async fn stop_instances(&mut self, ids: Vec<InstanceId>, then: StopThen) {
        let mut remaining = BTreeSet::new();
        let mut work = Vec::new();
        for id in ids {
            let Some(instance) = self.state.instances.get_mut(&id) else {
                continue;
            };
            // Already on its way down: wait for that, and see that it stays
            // down — one being stopped for failing its probe would otherwise
            // be restarted.
            if let Some(stop) = instance.stopping.as_mut() {
                stop.then = AfterStop::Inactive;
                remaining.insert(id);
                continue;
            }
            if !instance.is_live() {
                continue;
            }

            self.set_state(id, UnitState::Stopping);
            let incarnation = self.next_incarnation();
            let (done, exit) = oneshot::channel();
            let instance = self.instance_mut(id);
            // Cancel whichever background phase is in flight. A cancelled
            // build kills its process tree and reports nothing; taking the
            // process ends its probe.
            if let Some(build) = instance.build.take() {
                let _ = build.cancel.send(());
            }
            let running = instance.take_process();
            instance.stopping = Some(StopInFlight {
                incarnation,
                exit,
                then: AfterStop::Inactive,
            });
            work.push(StopWork {
                instance: id,
                definition: instance.definition.clone(),
                log_name: instance.log_name.clone(),
                running,
                incarnation,
                done,
            });
            remaining.insert(id);
        }

        if remaining.is_empty() {
            return self.conclude(then, Ok(())).await;
        }
        if !matches!(then, StopThen::Nothing) {
            self.stops.push(PendingStop { remaining, then });
        }
        if work.is_empty() {
            return;
        }
        let tx = self.manager_tx();
        let logs = self.process_logs.clone();
        tokio::spawn(async move {
            for stop in work {
                for cmd in &stop.definition.exec_stop {
                    // Stop hooks are best-effort: a failure shouldn't block
                    // the stop.
                    if let Err(e) =
                        run_oneshot_command(&stop.definition, cmd, &logs, &stop.log_name).await
                    {
                        tracing::warn!(unit = %stop.definition.name, "ExecStop command failed: {e}");
                    }
                }
                let exit = match stop.running {
                    Some(running) => (running.stop)(stop.definition.stop_timeout).await,
                    None => None,
                };
                // The exit first, then the word that it is there: whoever
                // hears of it finds it waiting.
                let _ = stop.done.send(exit);
                if let Some(tx) = &tx {
                    let _ = tx
                        .send(ManagerCommand::Stopped {
                            instance: stop.instance,
                            incarnation: stop.incarnation,
                        })
                        .await;
                }
            }
        });
    }

    /// Stop an instance's process and wait for it: mark stopping, run
    /// `ExecStop`, terminate the process, mark inactive. A no-op if it isn't
    /// running. One already on its way down is waited for instead.
    ///
    /// This is the stop that occupies the actor, for the one caller that
    /// cannot go on until the instance is down: one whose `ExecStartPost`
    /// failed is torn down before its start is reported as failed. Everything
    /// else stops instances through [`stop_instances`](Self::stop_instances).
    async fn shutdown_with(&mut self, id: InstanceId) {
        if self.wait_out_stop(id).await.is_some() {
            self.set_state(id, UnitState::Inactive);
            self.stop_settled(id).await;
            return;
        }
        if !self
            .state
            .instances
            .get(&id)
            .is_some_and(|instance| instance.is_live())
        {
            return;
        }

        self.set_state(id, UnitState::Stopping);
        // Cancel whichever background phase is in flight. A cancelled build
        // kills its process tree and reports nothing; an aborted probe just ends.
        let instance = self.instance_mut(id);
        if let Some(build) = instance.build.take() {
            let _ = build.cancel.send(());
        }
        if let Some(probe) = instance.probe.take() {
            probe.abort();
        }
        let unit = instance.definition.clone();
        let log_name = instance.log_name.clone();
        for cmd in &unit.exec_stop {
            // Stop hooks are best-effort: a failure shouldn't block shutdown.
            if let Err(e) = run_oneshot_command(&unit, cmd, &self.process_logs, &log_name).await {
                tracing::warn!(unit = %unit.name, "ExecStop command failed: {e}");
            }
        }
        self.terminate_process(id, unit.stop_timeout).await;
        self.set_state(id, UnitState::Inactive);
    }

    /// Tear an instance's process down and record its exit. Takes the handle
    /// out first, so any racing unsolicited exit report for it is discarded.
    /// Emits a `ProcessExited` event when the teardown reports an exit (a
    /// process; a processless resource reports `None` and emits nothing).
    async fn terminate_process(&mut self, id: InstanceId, grace: Duration) {
        let running = self
            .state
            .instances
            .get_mut(&id)
            .and_then(|instance| instance.take_process());
        let Some(running) = running else {
            return;
        };
        if let Some(exit) = (running.stop)(grace).await {
            if let Some(instance) = self.state.instances.get_mut(&id) {
                instance.last_exit = Some(exit.clone());
            }
            self.emit_process_exited(id, &exit);
        }
    }

    /// Begin stopping every unit bound to `name`, and those bound to them: it
    /// has gone down, and they go down with it. Nobody waits for them.
    async fn stop_bound_to(&mut self, name: &UnitName) {
        let mut order = vec![name.clone()];
        self.with_bound(&mut order);
        order.remove(0);
        if !order.is_empty() {
            // Boxed to break the async-fn cycle.
            Box::pin(self.begin_stops(order, StopThen::Nothing)).await;
        }
    }

    /// Stop every running instance, in global reverse-dependency order of
    /// their units. Units with no ordering between them stop together (see
    /// [`graph::shutdown_waves`]).
    async fn stop_all(&mut self) {
        for wave in graph::shutdown_waves(&self.state.units) {
            let ids: Vec<InstanceId> = wave
                .iter()
                .flat_map(|name| self.state.instances_of(name).map(|instance| instance.id))
                .collect();
            self.shutdown_together(&ids).await;
        }
        // Instances of retired units are already on their way down; see them
        // out, so that "everything has stopped" is true of them too.
        let rest: Vec<InstanceId> = self
            .state
            .instances
            .values()
            .filter(|instance| instance.is_live())
            .map(|instance| instance.id)
            .collect();
        self.shutdown_together(&rest).await;
        // Whatever was waiting on a stop has its answer: everything is down.
        // A restart caught halfway is not carried through, and neither is a
        // start that was waiting for its unit to be down.
        for stop in std::mem::take(&mut self.stops) {
            match stop.then {
                StopThen::Reply(reply) => {
                    let _ = reply.send(Ok(()));
                }
                StopThen::Start(pending) => abort(pending),
                StopThen::Nothing => {}
            }
        }
        for pending in std::mem::take(&mut self.stop_waiters)
            .into_values()
            .flatten()
        {
            abort(pending);
        }
        let names: BTreeSet<UnitName> = self
            .state
            .instances
            .values()
            .map(|instance| instance.unit.clone())
            .collect();
        for name in names {
            self.tidy(&name);
        }
    }

    /// Stop several instances at once, as [`shutdown_with`](Self::shutdown_with)
    /// stops one: each is marked stopping and runs its `ExecStop`, then all of
    /// them are terminated concurrently, each within its own stop timeout.
    async fn shutdown_together(&mut self, ids: &[InstanceId]) {
        let mut stopping = tokio::task::JoinSet::new();
        for &id in ids {
            let Some(instance) = self.state.instances.get_mut(&id) else {
                continue;
            };
            // Already on its way down, off the actor: see it out.
            if let Some(stop) = instance.stopping.take() {
                stopping.spawn(async move { (id, stop.exit.await.ok().flatten()) });
                continue;
            }
            if !instance.is_live() {
                continue;
            }

            self.set_state(id, UnitState::Stopping);
            let instance = self.instance_mut(id);
            // Cancel a build in flight; taking the process below ends a probe.
            if let Some(build) = instance.build.take() {
                let _ = build.cancel.send(());
            }
            let unit = instance.definition.clone();
            let log_name = instance.log_name.clone();
            for cmd in &unit.exec_stop {
                // Stop hooks are best-effort: a failure shouldn't block shutdown.
                if let Err(e) = run_oneshot_command(&unit, cmd, &self.process_logs, &log_name).await
                {
                    tracing::warn!(unit = %unit.name, "ExecStop command failed: {e}");
                }
            }
            let handle = self.instance_mut(id).take_process();
            stopping.spawn(async move {
                let exit = match handle {
                    Some(running) => (running.stop)(unit.stop_timeout).await,
                    None => None,
                };
                (id, exit)
            });
        }

        while let Some(stopped) = stopping.join_next().await {
            // A stop fn never panics in practice; if one did, the instance is
            // left stopping rather than reported as having stopped.
            let Ok((id, exit)) = stopped else {
                continue;
            };
            if let Some(exit) = exit {
                self.instance_mut(id).last_exit = Some(exit.clone());
                self.emit_process_exited(id, &exit);
            }
            self.set_state(id, UnitState::Inactive);
        }
        for &id in ids {
            self.fail_waiters(id, StartFailure::Aborted);
        }
    }

    /// Drop `name` from the configuration and begin stopping its instances,
    /// without waiting for them to stop. See [`Manager::retire`].
    async fn retire_unit(&mut self, name: &UnitName) -> Result<(), ManagerError> {
        if self.state.units.remove(name).is_none() {
            return Err(ManagerError::UnknownUnit(name.clone()));
        }
        // Nor a restart's second half: it would start the unit again, as
        // whatever is declared under its name by then.
        self.abort_restarts(name);
        self.abort_starts(name);
        let ids: Vec<InstanceId> = self
            .state
            .instances_of(name)
            .filter(|instance| instance.is_live())
            .map(|instance| instance.id)
            .collect();
        self.stop_instances(ids, StopThen::Nothing).await;
        self.tidy(name);
        Ok(())
    }

    /// `name` is being stopped: fail each start that has yet to bring it up,
    /// whichever instance or unit it is parked on. One waiting on a dependency
    /// of `name` would otherwise start `name` once the dependency came up.
    fn abort_starts(&mut self, name: &UnitName) {
        let mut aborted = Vec::new();
        // Parked on a build or a probe, or on a unit that is on its way down:
        // either way it has not happened yet, and now it is not to.
        let wants = |pending: &PendingStart| pending.remaining.iter().any(|b| &b.unit == name);
        self.waiters.retain(|_, parked| {
            let (stopped, kept) = std::mem::take(parked).into_iter().partition(wants);
            aborted.extend::<Vec<PendingStart>>(stopped);
            *parked = kept;
            !parked.is_empty()
        });
        self.stop_waiters.retain(|_, parked| {
            let (stopped, kept) = std::mem::take(parked).into_iter().partition(wants);
            aborted.extend::<Vec<PendingStart>>(stopped);
            *parked = kept;
            !parked.is_empty()
        });
        for pending in aborted {
            abort_for(name, pending);
        }
    }

    /// `name` is being stopped, and not to come back: fail each restart whose
    /// second half would bring it back up. Such a start waits on the
    /// restart's stop rather than being parked on a unit, so
    /// [`abort_starts`](Self::abort_starts) does not see it; a stop that
    /// joins the restart's would otherwise end with the unit running again,
    /// and its caller told it was stopped. The stop itself goes on, with
    /// nobody waiting on it.
    ///
    /// Not for a restart's own stop: a restart that joins another means the
    /// unit to come back too, and each start may cover units the other does
    /// not (the dependents that were running).
    fn abort_restarts(&mut self, name: &UnitName) {
        let (aborted, kept): (Vec<PendingStop>, Vec<PendingStop>) = std::mem::take(&mut self.stops)
            .into_iter()
            .partition(|stop| match &stop.then {
                StopThen::Start(pending) => pending.remaining.iter().any(|b| &b.unit == name),
                _ => false,
            });
        self.stops = kept;
        for stop in aborted {
            if let StopThen::Start(pending) = stop.then {
                abort_for(name, pending);
            }
        }
    }

    // ---- restarting & reloading ----------------------------------------

    /// Stop a unit (and its running dependents) and start it again, bringing
    /// the dependents that were running back up afterwards. Replies once
    /// everything is active again. Neither half occupies the actor: the stop
    /// runs off it. An exclusive unit's start is taken up when the stop has
    /// finished; the new instance of a unit that is not exclusive starts at
    /// once, while the old ones go.
    async fn restart_unit(
        &mut self,
        name: &UnitName,
        reply: Option<oneshot::Sender<Result<(), ManagerError>>>,
    ) {
        let Some(exclusive) = self.state.units.get(name).map(|unit| unit.exclusive) else {
            return finish(reply, Err(ManagerError::UnknownUnit(name.clone())));
        };
        // `resolve_stop_order` is dependents-first; the units that were up need
        // restoring afterwards in dependency order (its reverse).
        let stop_order = resolve_stop_order(&self.state.units, name);
        let were_up: Vec<UnitName> = stop_order
            .iter()
            .filter(|n| self.is_up(n))
            .cloned()
            .collect();

        // One start covering the unit and then each dependent that was up,
        // worked out before anything is stopped: a start that cannot be
        // planned is a reason not to stop.
        let mut remaining = VecDeque::new();
        for unit in std::iter::once(name).chain(were_up.iter().rev().filter(|d| *d != name)) {
            match self.start_queue(unit, None, None) {
                Ok(queue) => remaining.extend(queue),
                Err(err) => return finish(reply, Err(err)),
            }
        }
        let pending = PendingStart { remaining, reply };
        if exclusive {
            self.begin_stop(name, StopThen::Start(pending)).await;
        } else {
            self.begin_stop(name, StopThen::Nothing).await;
            self.advance(pending).await;
        }
    }

    /// Reload a unit's current instance in place. Falls back to a restart
    /// when the unit defines no `ExecReload`, or to a plain start when it
    /// isn't running.
    ///
    /// A unit whose instances overlap keeps each on the definition it started
    /// from, and a changed definition reaches only an instance started after
    /// the change: one whose current instance runs an older definition is
    /// restarted, a new instance coming up beside it, rather than having the
    /// new definition's hook run against a process the definition never
    /// started.
    async fn reload_unit(
        &mut self,
        name: &UnitName,
        reply: Option<oneshot::Sender<Result<(), ManagerError>>>,
    ) {
        let Some(unit) = self.state.units.get(name).cloned() else {
            return finish(reply, Err(ManagerError::UnknownUnit(name.clone())));
        };

        let Some(id) = self.state.current(name).filter(|_| self.is_up(name)) else {
            return self.start_unit(name, reply).await;
        };
        let older = !unit.exclusive && self.state.instances[&id].definition != unit;
        if unit.exec_reload.is_empty() || older {
            return self.restart_unit(name, reply).await;
        }

        let log_name = self.state.instances[&id].log_name.clone();
        self.set_state(id, UnitState::Reloading);
        for cmd in &unit.exec_reload {
            if let Err(e) = run_oneshot_command(&unit, cmd, &self.process_logs, &log_name).await {
                // The process is still running; report it active again.
                self.set_state(id, UnitState::Active);
                return finish(reply, Err(e));
            }
        }
        self.set_state(id, UnitState::Active);
        finish(reply, Ok(()));
    }

    // ---- config reload --------------------------------------------------

    /// Validate and apply a new desired config, then reconcile the runtime.
    async fn reload_config(
        &mut self,
        new_units: BTreeMap<UnitName, Unit>,
    ) -> Result<ReloadReport, ManagerError> {
        validate_units(&new_units)?;

        let old_units = std::mem::replace(&mut self.state.units, new_units);
        self.state.generation += 1;
        // A unit is running when an instance of it has (or is bringing up) a
        // process.
        let running: BTreeSet<UnitName> = self
            .state
            .instances
            .values()
            .filter(|instance| {
                instance.process.is_some()
                    || matches!(instance.state, UnitState::Active | UnitState::Reloading)
            })
            .map(|instance| instance.unit.clone())
            .collect();
        let plan = build_reload_plan(&old_units, &self.state.units, &running);

        let mut report = ReloadReport {
            added: plan.added,
            removed: plan.removed.clone(),
            unchanged: plan.unchanged,
            ..Default::default()
        };

        // Stop the instances of removed units, each with the definition it was
        // started from, in the background: each unit is reported as stopped
        // once its instances are on their way. Those already on their way down
        // are seen out the same way.
        for name in &plan.removed {
            self.abort_restarts(name);
            self.abort_starts(name);
            let ids: Vec<InstanceId> = self
                .state
                .instances_of(name)
                .filter(|instance| instance.is_live())
                .map(|instance| instance.id)
                .collect();
            self.stop_instances(ids, StopThen::Nothing).await;
            if plan.stop.contains(name) {
                report.stopped.push(name.clone());
            }
            // Instances still winding down are forgotten when they have.
            self.tidy(name);
        }

        // A restart or reload is reported as done once under way — it has a
        // stop to wait for, and perhaps a build or a readiness probe; only a
        // failure that is already known fails the reload.
        for name in &plan.restart {
            let (reply, mut rx) = oneshot::channel();
            self.restart_unit(name, Some(reply)).await;
            if let Ok(Err(err)) = rx.try_recv() {
                return Err(err);
            }
            report.restarted.push(name.clone());
            report.changed.push(name.clone());
        }
        for name in &plan.reload {
            let (reply, mut rx) = oneshot::channel();
            self.reload_unit(name, Some(reply)).await;
            if let Ok(Err(err)) = rx.try_recv() {
                return Err(err);
            }
            report.reloaded.push(name.clone());
            report.changed.push(name.clone());
        }

        Ok(report)
    }

    // ---- process exit & restart policy ---------------------------------

    /// Apply restart policy to a process that exited on its own.
    async fn handle_process_exit(&mut self, id: InstanceId, incarnation: u64, exit: ExitInfo) {
        // Discard reports from a process that's already been superseded.
        if !self.is_current_process(id, incarnation) {
            return;
        }

        {
            let instance = self.instance_mut(id);
            // Also ends its readiness probe, if it died before that passed.
            instance.take_process();
            instance.last_exit = Some(exit.clone());
        }
        self.emit_process_exited(id, &exit);
        self.apply_restart_policy(id, &exit).await;
    }

    /// Restart an instance that ended without being asked to, or give up on
    /// it. Only a unit's newest instance is restarted: an older one that ends
    /// has been replaced already — unless every newer one is down, which
    /// replaced nothing.
    async fn apply_restart_policy(&mut self, id: InstanceId, exit: &ExitInfo) {
        let instance = &self.state.instances[&id];
        let name = instance.unit.clone();
        if !self.state.units.contains_key(&name) {
            self.set_state(id, UnitState::Inactive);
            self.tidy(&name);
            return;
        }
        let unit = instance.definition.clone();

        let should_restart = !self.newer_instance_exists(id)
            && match unit.restart {
                RestartPolicy::Never => false,
                RestartPolicy::Always => true,
                RestartPolicy::OnFailure => !exit.is_success(),
            };

        if !should_restart {
            let state = if exit.is_success() {
                UnitState::Inactive
            } else {
                UnitState::Failed
            };
            self.set_state(id, state);
            self.fail_waiters(id, StartFailure::from_exit(exit));
            if !self.is_up(&name) {
                self.stop_bound_to(&name).await;
            }
            self.tidy(&name);
            return;
        }

        let attempt = self.count_restart(&name, &unit);
        if let Some(max) = unit.max_restarts
            && attempt > max
        {
            tracing::warn!(unit = %name, "exceeded max_restarts ({max}); marking failed");
            self.set_state(id, UnitState::Failed);
            self.fail_waiters(id, StartFailure::from_exit(exit));
            if !self.is_up(&name) {
                self.stop_bound_to(&name).await;
            }
            return;
        }

        // Mark it as coming back and schedule the (non-blocking) restart.
        self.set_state(id, UnitState::Starting);
        self.schedule_restart(id, unit.restart_delay_for(attempt));
    }

    /// Count an automatic restart of `name`, and return how many there have
    /// been within its restart window, this one included — or, if more, how
    /// many since it was last ready. A unit that never turns ready can take
    /// longer than the window over each attempt, and must still give up.
    fn count_restart(&mut self, name: &UnitName, unit: &Unit) -> u32 {
        let rt = self.runtime_mut(name);
        rt.restarts += 1;
        rt.restarts_since_ready += 1;
        let Some(window) = unit.restart_window else {
            return rt.restarts;
        };

        let now = Instant::now();
        while rt
            .recent_restarts
            .front()
            .is_some_and(|&at| now.duration_since(at) >= window)
        {
            rt.recent_restarts.pop_front();
        }
        rt.recent_restarts.push_back(now);
        (rt.recent_restarts.len() as u32).max(rt.restarts_since_ready)
    }

    /// Spawn a detached timer that asks the manager to restart instance `id`
    /// after `delay`, so the actor loop is never blocked on a sleep.
    fn schedule_restart(&self, id: InstanceId, delay: Duration) {
        let Some(tx) = self.manager_tx() else {
            return; // shutting down; nothing to restart into
        };
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = tx.send(ManagerCommand::RestartTick { instance: id }).await;
        });
    }

    /// Carry out a scheduled restart, unless the instance was stopped or
    /// already brought back up in the meantime, or a newer instance has
    /// started since: as when it exited, that one replaces it.
    async fn handle_restart_tick(&mut self, id: InstanceId) {
        let Some(instance) = self.state.instances.get(&id) else {
            return;
        };
        if !instance.awaits_restart() {
            return;
        }
        let name = instance.unit.clone();
        if self.newer_instance_exists(id) {
            self.set_state(id, UnitState::Inactive);
            self.tidy(&name);
            return;
        }
        // Nobody is waiting on an automatic restart; `finish` logs a failure.
        let pending = match self.start_queue(&name, Some(id), None) {
            Ok(remaining) => PendingStart {
                remaining,
                reply: None,
            },
            Err(err) => return finish(None, Err(err)),
        };
        self.advance(pending).await;
    }

    // ---- status ---------------------------------------------------------

    fn snapshot(&self) -> StatusSnapshot {
        let instance_status = |instance: &Instance| InstanceStatus {
            id: instance.id,
            state: instance.state,
            // While an instance builds, its build step is its process.
            pid: match (&instance.process, &instance.build) {
                (Some(process), _) => process.pid,
                (None, Some(build)) => Some(build.pid.load(Ordering::Relaxed)).filter(|p| *p != 0),
                (None, None) => None,
            },
            last_exit: instance.last_exit.clone(),
            ready: instance.ready,
        };
        let units = self
            .state
            .units
            .iter()
            .map(|(name, unit)| {
                let current = self.state.current(name);
                let status = current.map(|id| instance_status(&self.state.instances[&id]));
                UnitStatus {
                    name: name.clone(),
                    description: unit.description.clone(),
                    state: status.as_ref().map_or(UnitState::Inactive, |s| s.state),
                    pid: status.as_ref().and_then(|s| s.pid),
                    last_exit: status.as_ref().and_then(|s| s.last_exit.clone()),
                    restarts: self.state.runtime.get(name).map_or(0, |r| r.restarts),
                    ready: status.as_ref().is_some_and(|s| s.ready),
                    instance: current,
                    instances: self.state.instances_of(name).map(instance_status).collect(),
                }
            })
            .collect();
        StatusSnapshot {
            generation: self.state.generation,
            units,
            dropped_events: self.events.dropped(),
            dropped_log_lines: self.process_logs.dropped(),
        }
    }

    // ---- helpers --------------------------------------------------------

    fn manager_tx(&self) -> Option<mpsc::Sender<ManagerCommand>> {
        self.self_tx.upgrade()
    }

    fn next_incarnation(&mut self) -> u64 {
        self.next_incarnation += 1;
        self.next_incarnation
    }

    fn new_instance_id(&self) -> InstanceId {
        next_instance_id(&self.instance_ids)
    }

    /// Whether `incarnation` is instance `id`'s running process, so that a
    /// report about it still applies.
    fn is_current_process(&self, id: InstanceId, incarnation: u64) -> bool {
        self.state
            .instances
            .get(&id)
            .and_then(|instance| instance.process.as_ref())
            .is_some_and(|h| h.incarnation == incarnation)
    }

    /// Whether the unit's current instance is active, building, starting, or
    /// reloading.
    fn is_up(&self, name: &UnitName) -> bool {
        self.state
            .current(name)
            .is_some_and(|id| self.state.instances[&id].state.is_up())
    }

    /// Whether any instance of `name` is up.
    fn has_up(&self, name: &UnitName) -> bool {
        self.state
            .instances_of(name)
            .any(|instance| instance.state.is_up())
    }

    /// Whether any instance of `name` is on its way down.
    fn has_stopping(&self, name: &UnitName) -> bool {
        self.state
            .instances_of(name)
            .any(|instance| instance.stopping.is_some() || instance.state == UnitState::Stopping)
    }

    /// Whether `id` is one [`Manager::instance_id`] handed out.
    fn issued(&self, id: InstanceId) -> bool {
        id.0 > 0 && id.0 <= self.instance_ids.load(Ordering::Relaxed)
    }

    /// Whether the unit of instance `id` has an instance newer than it that
    /// runs, or is on its way: one that is down replaced nothing.
    fn newer_instance_exists(&self, id: InstanceId) -> bool {
        use std::ops::Bound::{Excluded, Unbounded};
        let name = &self.state.instances[&id].unit;
        self.state
            .instances
            .range((Excluded(id), Unbounded))
            .any(|(_, instance)| &instance.unit == name && instance.is_live())
    }

    /// Forget the instances of `name` that are down and are neither its
    /// current one nor its newest (one about to start is not up yet) — or,
    /// once the unit is gone from the configuration, all those that are down,
    /// and with the last of them what its instances shared.
    fn tidy(&mut self, name: &UnitName) {
        let configured = self.state.units.contains_key(name);
        let current = self.state.current(name);
        let newest = self.state.instances_of(name).last().map(|i| i.id);
        let down: Vec<InstanceId> = self
            .state
            .instances_of(name)
            .filter(|instance| {
                !instance.is_live()
                    && (!configured
                        || (Some(instance.id) != current && Some(instance.id) != newest))
            })
            .map(|instance| instance.id)
            .collect();
        for id in down {
            self.state.instances.remove(&id);
        }
        if !configured && self.state.instances_of(name).next().is_none() {
            self.state.runtime.remove(name);
        }
    }

    /// Get the shared runtime entry for `name`, creating one if absent.
    fn runtime_mut(&mut self, name: &UnitName) -> &mut UnitRuntime {
        self.state.runtime.entry(name.clone()).or_default()
    }

    /// The instance `id`, which the caller knows to exist.
    fn instance_mut(&mut self, id: InstanceId) -> &mut Instance {
        self.state
            .instances
            .get_mut(&id)
            .expect("an instance the manager is acting on exists")
    }

    /// Set an instance's state, emitting a `UnitStateChanged` event when it
    /// actually changes. The single choke point for state transitions.
    fn set_state(&mut self, id: InstanceId, state: UnitState) {
        let instance = self.instance_mut(id);
        let old = instance.state;
        if old == state {
            return;
        }
        instance.state = state;
        let generation = instance.generation;
        // The cause rides along while the instance is coming up, and is spent
        // once it has arrived somewhere.
        let cause = match state {
            UnitState::Building | UnitState::Starting => instance.cause.clone(),
            _ => instance.cause.take().and(None),
        };
        let exit = match state {
            UnitState::Failed => instance.last_exit.clone(),
            _ => None,
        };
        let unit = instance.unit.clone();
        self.events
            .emit_lifecycle(SupervisorEvent::UnitStateChanged(UnitStateChanged {
                seq: self.events.next_seq(),
                unit,
                instance: id,
                generation,
                old,
                new: state,
                cause,
                exit,
                timestamp: SystemTime::now(),
            }));
    }

    fn reset_restarts(&mut self, name: &UnitName) {
        if let Some(rt) = self.state.runtime.get_mut(name) {
            rt.restarts = 0;
            rt.recent_restarts.clear();
            rt.restarts_since_ready = 0;
        }
    }

    /// Mark a running instance ready, emitting a `UnitReady` event.
    fn mark_ready(&mut self, id: InstanceId) {
        let instance = self.instance_mut(id);
        instance.ready = true;
        let generation = instance.generation;
        let unit = instance.unit.clone();
        self.runtime_mut(&unit).restarts_since_ready = 0;
        self.events
            .emit_lifecycle(SupervisorEvent::UnitReady(UnitReadyEvent {
                seq: self.events.next_seq(),
                unit,
                instance: id,
                generation,
                timestamp: SystemTime::now(),
            }));
    }

    /// Mark an instance failed with no running process, recording a synthetic
    /// exit (`code` is the build step's exit code, when that is what failed).
    /// Emits a `UnitStateChanged` (via `set_state`) but not a `ProcessExited`
    /// — its main process never ran.
    fn mark_failed(&mut self, id: InstanceId, reason: ExitReason, code: Option<i32>) {
        // Recorded first, so the state change reports it.
        let instance = self.instance_mut(id);
        instance.take_process();
        instance.last_exit = Some(ExitInfo {
            code,
            reason,
            at: SystemTime::now(),
        });
        self.set_state(id, UnitState::Failed);
    }

    /// Emit a `ProcessExited` event for instance `id` from the given exit info.
    fn emit_process_exited(&self, id: InstanceId, exit: &ExitInfo) {
        let Some(instance) = self.state.instances.get(&id) else {
            return;
        };
        self.events
            .emit_lifecycle(SupervisorEvent::ProcessExited(ProcessExitedEvent {
                seq: self.events.next_seq(),
                unit: instance.unit.clone(),
                instance: id,
                generation: instance.generation,
                status: exit.code,
                reason: exit.reason,
                timestamp: exit.at,
            }));
    }
}

/// Deliver a start's outcome to whoever is waiting on it. With nobody waiting
/// (an automatic restart, or a caller that has gone away) a failure is logged.
fn finish(
    reply: Option<oneshot::Sender<Result<(), ManagerError>>>,
    result: Result<(), ManagerError>,
) {
    let undelivered = match reply {
        Some(reply) => reply.send(result).err(),
        None => Some(result),
    };
    if let Some(Err(err)) = undelivered {
        tracing::warn!("start failed: {err}");
    }
}

/// Fail a start that will not bring `name` up after all: `name` is being
/// stopped. Blamed on `name`, on behalf of the unit the start was bringing
/// it up for.
fn abort_for(name: &UnitName, pending: PendingStart) {
    let on_behalf_of = pending
        .remaining
        .iter()
        .find(|b| &b.unit == name)
        .map(|b| b.on_behalf_of.clone())
        .unwrap_or_else(|| name.clone());
    let err = blame(
        name.clone(),
        on_behalf_of,
        StartFailure::Aborted.to_error(name),
    );
    finish(pending.reply, Err(err));
}

/// Fail a start that will not be carried out: what it was waiting on was
/// stopped for good.
fn abort(pending: PendingStart) {
    let Some(bring) = pending.remaining.front().cloned() else {
        return finish(pending.reply, Ok(()));
    };
    let err = StartFailure::Aborted.to_error(&bring.unit);
    finish(
        pending.reply,
        Err(blame(bring.unit, bring.on_behalf_of, err)),
    );
}

/// The error for `unit` failing to start while being brought up on behalf of
/// `on_behalf_of`: the failure itself when they are the same unit, otherwise a
/// [`ManagerError::DependencyFailed`] wrapping it.
fn blame(unit: UnitName, on_behalf_of: UnitName, source: ManagerError) -> ManagerError {
    if unit == on_behalf_of {
        source
    } else {
        ManagerError::DependencyFailed {
            unit: on_behalf_of,
            dependency: unit,
            source: Box::new(source),
        }
    }
}

/// Drain the event stream to the `tracing` log, reassembling build output
/// chunks into whole lines per `(unit, stream)`. Used by [`Manager::new`], when
/// no caller consumes the stream.
async fn drain_to_tracing(mut events: mpsc::Receiver<SupervisorEvent>) {
    let mut buffers: BTreeMap<(UnitName, OutputStream), Vec<u8>> = BTreeMap::new();

    let log_line = |unit: &UnitName, stream: OutputStream, line: &[u8]| {
        let text = String::from_utf8_lossy(line);
        let text = text.trim_end_matches(['\r', '\n']);
        match stream {
            OutputStream::Stdout => tracing::info!(unit = %unit, "{text}"),
            OutputStream::Stderr => tracing::warn!(unit = %unit, "{text}"),
        }
    };

    while let Some(event) = events.recv().await {
        if let SupervisorEvent::Output(out) = event {
            let buf = buffers.entry((out.unit.clone(), out.stream)).or_default();
            buf.extend_from_slice(&out.bytes);
            // Flush every complete line, keeping any trailing partial line.
            while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                log_line(&out.unit, out.stream, &buf[..nl]);
                buf.drain(..=nl);
            }
        }
    }

    // Flush any trailing partial lines left when the stream closed.
    for ((unit, stream), buf) in buffers {
        if !buf.is_empty() {
            log_line(&unit, stream, &buf);
        }
    }
}
