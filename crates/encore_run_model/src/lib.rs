//! `encore_run_model` — what a run *says*, independent of who is listening.
//!
//! A run produces a flat stream of [`RunEvent`]s: requests start and end, lines
//! are logged, services build and come up, files change. Read in arrival order
//! that stream is an interleaved mess, so everything that presents a run goes
//! through the same two steps first:
//!
//! 1. The [`Correlator`] attributes each event to an **entry** — a request and
//!    everything it caused, one service's startup, one reload — and emits
//!    [`Record`]s that say which entry they belong to and how deep.
//! 2. A consumer arranges the records. The TUI folds them into a [`Feed`] of
//!    entries it can redraw in place; the [`Serializer`] puts them in an order
//!    where no two entries interleave, which is the NDJSON `encore run --json`
//!    writes and the run log keeps. [`Pretty`] formats that NDJSON for people.
//!
//! See `encore_run_tui`'s `DESIGN.md` for how the pieces are used.

mod correlate;
pub mod event;
mod feed;
mod pretty;
mod record;
mod serialize;
mod time;

pub use correlate::Correlator;
pub use event::{RunEvent, Stamped};
pub use feed::{Entry, Feed, Row};
pub use pretty::{Pretty, Style, display_app_name, policy_summary};
pub use record::{
    Ev, Level, LogRec, OutputRec, PolicyRec, Record, ReqEnd, ReqStart, StartRec, StartupEnd,
    StartupStart, frontends_added, stale_counts,
};
pub use serialize::Serializer;
pub use time::{TimeFmt, human_ms, to_rfc3339};
