//! The error type returned by manager operations.

use crate::unit::UnitName;

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error("unknown unit: {0}")]
    UnknownUnit(UnitName),
    #[error("unknown instance: {0}")]
    UnknownInstance(crate::state::InstanceId),
    /// An instance was asked for as one of a unit it is not an instance of.
    #[error("instance {instance} is an instance of unit {unit}")]
    InstanceOfAnotherUnit {
        instance: crate::state::InstanceId,
        unit: UnitName,
    },
    /// An instance was asked for beside one that is up, of a unit whose
    /// instances may not overlap.
    #[error("unit {unit} is exclusive and already has an instance up")]
    Exclusive { unit: UnitName },

    #[error("dependency cycle detected involving unit {0}")]
    DependencyCycle(UnitName),

    /// A unit's name holds [`INSTANCE_MARK`](crate::process_logs::INSTANCE_MARK),
    /// which names an instance's process log file after its unit's: the two
    /// could not be told apart.
    #[error("unit name {0:?} holds {mark:?}, which names a unit's instances", mark = crate::process_logs::INSTANCE_MARK)]
    InvalidUnitName(UnitName),

    #[error("unit {unit} requires missing dependency {dependency}")]
    MissingDependency {
        unit: UnitName,
        dependency: UnitName,
    },

    #[error("failed to start required dependency {dependency} of {unit}: {source}")]
    DependencyFailed {
        unit: UnitName,
        dependency: UnitName,
        #[source]
        source: Box<ManagerError>,
    },

    #[error("command for unit {unit} failed: {program} exited with {code}")]
    CommandFailed {
        unit: UnitName,
        program: String,
        /// The exit code, or -1 if terminated by a signal.
        code: i32,
    },

    #[error("command for unit {unit} timed out: {program} ran longer than {timeout:?}")]
    CommandTimedOut {
        unit: UnitName,
        program: String,
        timeout: std::time::Duration,
    },

    #[error("failed to spawn {program} for unit {unit}: {source}")]
    Spawn {
        unit: UnitName,
        program: String,
        #[source]
        source: std::io::Error,
    },

    #[error("unit {unit} failed to start: {source}")]
    ExecFailed {
        unit: UnitName,
        #[source]
        source: crate::executor::ExecError,
    },

    #[error("build for unit {unit} failed: {program} exited with {code}")]
    BuildFailed {
        unit: UnitName,
        program: String,
        /// The exit code, or -1 if terminated by a signal.
        code: i32,
    },

    #[error("unit {unit} did not become ready in time")]
    NotReady { unit: UnitName },

    /// Something already served where the unit's readiness probe connects,
    /// which is the unit's own, before the unit was spawned.
    #[error("unit {unit} was not started: something else already serves at {target}")]
    AddressTaken { unit: UnitName, target: String },

    #[error("unit {unit} exited before it became ready{}", exit_suffix(*.code))]
    ExitedBeforeReady {
        unit: UnitName,
        /// The exit code, or `None` if killed by a signal.
        code: Option<i32>,
    },

    /// The unit was stopped while a start for it was still in flight.
    #[error("start of unit {unit} was aborted because the unit was stopped")]
    Aborted { unit: UnitName },

    /// A start that was already in flight for the unit failed. Every caller
    /// waiting on that start gets this, carrying the original error's message.
    #[error("unit {unit} failed to start: {detail}")]
    StartFailed { unit: UnitName, detail: String },

    /// The manager actor has shut down and is no longer accepting commands.
    #[error("process manager is no longer running")]
    ManagerGone,
}

/// ` (exit code N)` for a known exit code, empty for a signal.
fn exit_suffix(code: Option<i32>) -> String {
    code.map(|c| format!(" (exit code {c})"))
        .unwrap_or_default()
}
