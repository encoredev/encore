//! The execution seam: how a unit is actually brought up and torn down.
//!
//! procmgr owns the parts that are the same for every unit — the dependency
//! graph, the state machine, restart policy, reconciliation, and the event
//! stream. *What a unit does* when it starts and stops is delegated to a
//! [`UnitExecutor`] trait object carried by the [`Unit`]. The manager drives
//! every unit uniformly by calling [`UnitExecutor::start`]; it never enumerates
//! kinds.
//!
//! procmgr ships one executor, [`ProcessExec`](crate::process::ProcessExec), for
//! a supervised OS process (the historical behaviour). Callers add their own —
//! e.g. an infrastructure resource that activates a database cluster instead of
//! spawning a child — without procmgr knowing anything about them.
//!
//! ## Equality
//!
//! The executor is deliberately *not* part of [`Unit`] equality. A unit is built
//! once per name and re-sent unchanged on later [`reload_config`]s, so the
//! reconciler only needs `Unit`'s plain fields to tell added/removed/unchanged
//! apart; the executor is treated as determined by the unit name. The trade-off
//! is that re-installing a name with a *changed* executor is not auto-detected as
//! a change — if that is ever needed, add a config fingerprint to this trait.
//!
//! [`Unit`]: crate::unit::Unit
//! [`reload_config`]: crate::Manager::reload_config

use std::any::Any;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::manager::ManagerCommand;
use crate::process_logs::LogFiles;
use crate::state::{ExitInfo, InstanceId};
use crate::unit::{Unit, UnitName};

/// A boxed, `Send` future — the currency of the `dyn`-friendly executor API.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The teardown action for a [`Running`] unit. Called with the stop grace period;
/// returns the unit's exit if one is observed (a process's terminate exit;
/// `None` for a resource that just deactivates). `'static` because it is stored
/// in the [`Running`] handle and invoked long after `start` returned.
pub type StopFn = Box<dyn FnOnce(Duration) -> BoxFuture<'static, Option<ExitInfo>> + Send>;

/// Everything an executor needs to bring a unit up. Borrowed for the duration of
/// [`UnitExecutor::start`].
///
/// Executors typically read [`unit`](Self::unit)/[`incarnation`](Self::incarnation)
/// and otherwise pass the context straight to
/// [`spawn_supervised`](crate::process::spawn_supervised), which consumes the
/// internal plumbing (the process log files and the manager channel).
pub struct StartContext<'a> {
    /// The unit being started — its name, environment, working directory: the
    /// definition the instance was started from.
    pub unit: &'a Unit,
    /// The instance of the unit being started.
    pub instance: InstanceId,
    /// A unique id for this activation, used to discard stale exit reports.
    pub incarnation: u64,
    /// The config generation this activation belongs to.
    pub generation: u64,
    /// The process log files [`spawn_supervised`](crate::process::spawn_supervised)
    /// writes process output to. Internal plumbing.
    pub(crate) process_logs: &'a std::sync::Arc<LogFiles>,
    /// The process log file the instance writes to. Internal plumbing.
    pub(crate) log_name: &'a UnitName,
    /// A channel back to the manager actor, used by
    /// [`spawn_supervised`](crate::process::spawn_supervised) to report an
    /// unsolicited process exit. Internal plumbing.
    pub(crate) manager_tx: mpsc::Sender<ManagerCommand>,
}

impl StartContext<'_> {
    /// Report an unsolicited exit of this activation. Stop the reporter during
    /// intentional teardown; reports from superseded activations are ignored.
    pub fn exit_reporter(
        &self,
    ) -> impl FnOnce(ExitInfo) -> BoxFuture<'static, ()> + Send + 'static + use<> {
        let manager_tx = self.manager_tx.clone();
        let instance = self.instance;
        let incarnation = self.incarnation;
        move |exit| -> BoxFuture<'static, ()> {
            Box::pin(async move {
                let _ = manager_tx
                    .send(ManagerCommand::ProcessExited {
                        instance,
                        incarnation,
                        exit,
                    })
                    .await;
            })
        }
    }
}

/// A handle to a started unit, held by the manager in
/// [`UnitRuntime::process`](crate::state::UnitRuntime::process).
///
/// Dropping it does not stop the unit; the manager always tears down explicitly
/// via [`Running::stop`].
pub struct Running {
    /// The OS process id, if this unit is backed by one (for status snapshots).
    /// `None` for processless units such as infrastructure resources.
    pub pid: Option<u32>,
    /// The telemetry identity assigned at launch, if this is a supervised process.
    pub service_instance_id: Option<String>,
    /// The activation id this handle corresponds to.
    pub incarnation: u64,
    /// Tear the unit down. See [`StopFn`].
    pub stop: StopFn,
}

impl Running {
    /// A handle for a processless unit (e.g. an infrastructure resource): no pid,
    /// with `stop` running the given teardown once.
    pub fn resource(incarnation: u64, stop: StopFn) -> Self {
        Running {
            pid: None,
            service_instance_id: None,
            incarnation,
            stop,
        }
    }

    /// A processless resource handle whose teardown runs `on_stop` once (the stop
    /// grace period is ignored, and no exit is reported). The ergonomic form of
    /// [`Running::resource`] for executors that just need to run an async
    /// deactivation on stop.
    pub fn resource_with<F, Fut>(incarnation: u64, on_stop: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Running {
            pid: None,
            service_instance_id: None,
            incarnation,
            stop: Box::new(
                move |_grace: Duration| -> BoxFuture<'static, Option<ExitInfo>> {
                    Box::pin(async move {
                        on_stop().await;
                        None
                    })
                },
            ),
        }
    }
}

/// An error from [`UnitExecutor::start`]. Wraps a human-facing message and an
/// optional underlying error, so any executor can report a failure without
/// procmgr enumerating their error types. A start failure aborts the unit's
/// start (and any dependent's start, surfaced as
/// [`DependencyFailed`](crate::ManagerError::DependencyFailed)).
#[derive(Debug)]
pub struct ExecError {
    pub message: String,
    pub source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl std::fmt::Display for ExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Render the underlying cause too: every `ManagerError` layer above us
        // interpolates `{source}`, so including ours here lets the root cause
        // (e.g. "Docker is not installed") reach the top-level message instead of
        // dead-ending at this layer's summary.
        match &self.source {
            Some(source) => write!(f, "{}: {source}", self.message),
            None => write!(f, "{}", self.message),
        }
    }
}

impl std::error::Error for ExecError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|s| &**s as &(dyn std::error::Error + 'static))
    }
}

impl ExecError {
    /// An error with just a message.
    pub fn new(message: impl Into<String>) -> Self {
        ExecError {
            message: message.into(),
            source: None,
        }
    }

    /// An error with a message and an underlying cause.
    pub fn with_source(
        message: impl Into<String>,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Self {
        ExecError {
            message: message.into(),
            source: Some(source.into()),
        }
    }
}

/// How a unit is executed. Carried by [`Unit`] as a trait object so the manager
/// drives any kind of unit uniformly.
#[async_trait]
pub trait UnitExecutor: Send + Sync + std::fmt::Debug {
    /// Bring the unit up. The manager has already run the unit's `exec_start_pre`
    /// hooks. Return a [`Running`] handle the manager holds; an `Err` fails the
    /// unit's start.
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError>;

    /// Called once the unit is about to be started — its build step and
    /// `exec_start_pre` hooks done — and before the manager checks that
    /// nothing serves where a unit that owns its address is to
    /// ([`Readiness::owned`](crate::Readiness::owned)). An executor that
    /// kept something for the unit until it starts lets go of it here: the
    /// port it is to listen on, held so that nothing else took it while the
    /// unit was built. Does nothing by default.
    async fn prepare(&self) {}

    /// Downcast support, for recovering a concrete executor (e.g. the
    /// [`CommandSpec`](crate::CommandSpec) behind a process unit). Not used for
    /// equality. Implementations are one line: `fn as_any(&self) -> &dyn Any { self }`.
    fn as_any(&self) -> &dyn Any;
}
