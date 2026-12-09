//! The events the Run TUI renders and the commands it sends back.
//!
//! The event model itself lives in [`encore_run_model`], which every way of
//! presenting a run shares; it is re-exported here so a host only needs this
//! crate.

pub use encore_run_model::Stamped;
pub use encore_run_model::event::*;

/// Something the TUI asks its host (the CLI adapter, or the demo) to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TuiCommand {
    /// Detach from the session gracefully (first quit): the session keeps
    /// running, the daemon's. The host closes the request stream; the TUI
    /// keeps rendering until it sees [`RunEvent::Exit`].
    Stop,
    /// Force-quit immediately (second quit, or a hard error).
    ForceQuit,
    /// Send this command to the run.
    Run(Command),
    /// Open this URL in the user's browser: one clicked on. The terminal
    /// would open it itself, as the hyperlink it is, but most send a click to
    /// the TUI while it has the mouse, cmd-click included.
    OpenUrl(String),
}
