//! The event model the Build TUI renders.
//!
//! [`BuildEvent`] is the stream the TUI consumes — the Rust mirror of the
//! `BuildMessage` proto (see `crates/encore_cli/src/build_ui.rs` for the wire
//! adapter). The daemon produces these; the `demo` example produces them too,
//! which keeps the TUI runnable and testable without a daemon.

/// A single message on the build event stream.
#[derive(Clone, Debug)]
pub enum BuildEvent {
    /// The build has started; carries the app identity and service count.
    Started(BuildInfo),
    /// A service moved along the build lifecycle (pending → building → …).
    ServiceState(ServiceUpdate),
    /// A chunk of output, tagged with the emitting service ("" = build-level).
    Output(OutputChunk),
    /// A compile/parse diagnostic — a Problem.
    Diagnostic(Diagnostic),
    /// The build finished; carries the overall exit code.
    Exit(i32),
}

/// The kind of artifact a build produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind {
    Dist,
    Oci,
    Docker,
}

impl TargetKind {
    /// The short label shown in the header.
    pub fn label(self) -> &'static str {
        match self {
            TargetKind::Dist => "dist",
            TargetKind::Oci => "oci",
            TargetKind::Docker => "docker",
        }
    }
}

/// The identity of a build.
#[derive(Clone, Debug)]
pub struct BuildInfo {
    pub app: String,
    pub target: TargetKind,
    pub service_count: u32,
}

/// A service's position in the build lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildState {
    Pending,
    Building,
    Packaging,
    Done,
    Failed,
    /// Locally applied when the user aborts a running build.
    Cancelled,
}

impl BuildState {
    /// The short label shown in a status row.
    pub fn label(self) -> &'static str {
        match self {
            BuildState::Pending => "pending",
            BuildState::Building => "building",
            BuildState::Packaging => "packaging",
            BuildState::Done => "done",
            BuildState::Failed => "failed",
            BuildState::Cancelled => "cancelled",
        }
    }

    /// Whether this is a terminal state (nothing more will happen to the service).
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            BuildState::Done | BuildState::Failed | BuildState::Cancelled
        )
    }

    /// Whether this state counts as a successful build.
    pub fn is_ok(self) -> bool {
        matches!(self, BuildState::Done)
    }
}

/// A per-service lifecycle update. `detail` is terminal-only (a reason on
/// `Failed`); streaming progress arrives as [`BuildEvent::Output`].
#[derive(Clone, Debug)]
pub struct ServiceUpdate {
    pub service: String,
    pub state: BuildState,
    pub detail: Option<String>,
}

/// A line of output, tagged with the emitting service (`""` = build-level).
#[derive(Clone, Debug)]
pub struct OutputChunk {
    pub service: String,
    pub line: String,
    pub is_stderr: bool,
    /// The daemon's emit time as `HH:MM:SS.mmm` (empty when unstamped, e.g. the
    /// demo). Rendered as a dim prefix on the log line.
    pub ts: String,
}

/// The severity of a diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// A problem: a compile/parse diagnostic that blocked the build.
#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub severity: Severity,
    /// A one-line summary for the Problems list.
    pub summary: String,
    /// The full rendering (may be multi-line), shown in the Problems view.
    pub rendered: String,
    /// A fatal problem means nothing can be built — the TUI opens Problems.
    pub fatal: bool,
}

/// Feedback from the renderer to its host (the CLI adapter, or the demo).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TuiCommand {
    /// The renderer accepted an Exit, so quitting now dismisses the result.
    Finished(i32),
    /// Abort the running build (first quit). The host drops the response stream,
    /// which the daemon observes and cancels — killing its child processes.
    /// Unlike `run`, no final `Exit` can arrive after this, so the model paints
    /// the cancelled state itself.
    Stop,
    /// Quit immediately (second quit, or quitting an already-finished build).
    ForceQuit,
}
