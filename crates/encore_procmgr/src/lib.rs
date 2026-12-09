//! A systemd-inspired — but deliberately smaller — process manager built on
//! Tokio.
//!
//! The core idea is to keep two things separate:
//!
//! - **Desired state** — a declarative set of [`Unit`]s describing what *could*
//!   run (their commands, environment, dependencies, restart policy).
//! - **Actual state** — the runtime view of what *is* running, owned by a
//!   single actor task.
//!
//! A [`Manager`] is a cheap, cloneable handle that talks to that actor over a
//! channel. All mutation of runtime state happens inside the actor, one command
//! at a time, so there is no shared mutable state spread across tasks and no
//! locking. Each running process gets its own task (see [`process`]) whose only
//! job is to wait for the child, accept terminate/kill requests, and report the
//! exit back to the manager — policy (restarts, ordering, reconciliation) lives
//! entirely in the manager.
//!
//! ```no_run
//! # use std::collections::BTreeMap;
//! # use encore_procmgr::{Manager, ProcessLogs, Unit, UnitName, CommandSpec};
//! # async fn run() -> Result<(), encore_procmgr::ManagerError> {
//! let mut units = BTreeMap::new();
//! let name = UnitName::new("api");
//! units.insert(name.clone(), Unit::new(name.clone(), CommandSpec::new("api-server", ["--listen", ":8080"])));
//!
//! let manager = Manager::new(units, ProcessLogs::new("/var/log/app"));
//! manager.start("api").await?;
//! let status = manager.status().await?;
//! manager.stop("api").await?;
//! # Ok(())
//! # }
//! ```
//!
//! ## Module layout
//!
//! - [`unit`]: the declarative [`Unit`] type and its pieces.
//! - [`executor`]: the [`UnitExecutor`] seam — how a unit is run.
//! - [`state`]: runtime state ([`UnitState`], [`UnitRuntime`], snapshots).
//! - [`graph`]: dependency-graph ordering and validation.
//! - [`process`]: the built-in process executor and supervision tasks.
//! - [`readiness`]: probing a started unit until it serves.
//! - [`reconcile`]: diffing old vs new config into a [`ReloadPlan`].
//! - [`events`]: the [`SupervisorEvent`] lifecycle and build output stream.
//! - [`process_logs`]: process output, written to files.
//! - [`manager`]: the actor, its command protocol, and the [`Manager`] handle.
//! - [`config`]: parsing a declarative TOML config into [`Unit`]s.

pub mod config;
pub mod error;
pub mod events;
pub mod executor;
pub mod graph;
pub mod manager;
pub mod process;
pub mod process_logs;
pub mod readiness;
pub mod reconcile;
pub mod state;
pub mod unit;

pub use error::ManagerError;
pub use events::{
    OutputBackpressure, OutputEvent, OutputStream, ProcessExitedEvent, SupervisorConfig,
    SupervisorEvent, UnitReadyEvent, UnitStateChanged,
};
pub use executor::{BoxFuture, ExecError, Running, StartContext, StopFn, UnitExecutor};
pub use manager::{Manager, ManagerCommand, Stopping};
pub use process::{ProcessExec, SERVICE_INSTANCE_ID_ENV, spawn_supervised};
pub use process_logs::{INSTANCE_MARK, ProcessLogs, instance_log_name};
pub use reconcile::{ReloadPlan, ReloadReport, UnitChangeImpact};
pub use state::{
    ExitInfo, ExitReason, Instance, InstanceId, InstanceStatus, ManagerState, MeasuredProcess,
    StatusSnapshot, UnitRuntime, UnitState, UnitStatus,
};
pub use unit::{
    CommandSpec, Dependencies, ExecStopPost, Probe, Readiness, RestartPolicy, Unit, UnitName,
};
