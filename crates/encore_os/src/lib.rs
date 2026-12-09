//! Operating-system capabilities shared by Encore tooling.

pub mod fs;
pub mod ipc;
pub mod process;
pub mod rlimit;
pub mod signal;

#[cfg(windows)]
mod stop_event;
