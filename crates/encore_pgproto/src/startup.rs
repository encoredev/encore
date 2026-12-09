//! Startup-phase helpers.
//!
//! The startup message is untagged and is normally parsed once, before the
//! query phase begins. A proxy that already parses it (e.g. to route the
//! connection) can pass the resulting [`StartupData`] to
//! [`crate::Session::note_startup`] so the trace records the connecting
//! `user`/`database`.

pub use postgres_protocol::message::startup::{CancelData, StartupData, StartupRequest};

/// Read a startup parameter (e.g. `"user"`, `"database"`, `"application_name"`)
/// as a UTF-8 string.
///
/// Mirrors the helper used by the daemon's Postgres proxy.
pub fn param(info: &StartupData, key: &str) -> Option<String> {
    info.parameters
        .get(key)
        .map(|v| String::from_utf8_lossy(v).into_owned())
}
