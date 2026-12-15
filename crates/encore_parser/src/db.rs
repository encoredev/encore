//! The salsa database. The [`Db`] trait is deliberately language-agnostic — it
//! adds nothing to `salsa::Database`. Any parser-specific state is owned by each
//! language frontend (`ts`, `go`, …), not the database, so adding a language
//! never touches this file.

use std::sync::{Arc, Mutex};

/// The query interface used by all tracked functions in this crate.
#[salsa::db]
pub trait Db: salsa::Database {}

/// The concrete salsa database.
#[salsa::db]
#[derive(Clone)]
pub struct Database {
    storage: salsa::Storage<Self>,
    /// Optional recording of raw salsa events. `None` unless the database was
    /// built with [`Database::with_event_log`]. The incremental-behavior tests
    /// drain this via [`Database::take_events`] and inspect it with the helpers
    /// in [`crate::testing`] to assert exactly which queries (re-)ran.
    events: Option<Arc<Mutex<Vec<salsa::Event>>>>,
}

impl Default for Database {
    fn default() -> Self {
        Self::new()
    }
}

impl Database {
    pub fn new() -> Self {
        // With no callback Salsa skips constructing events entirely. In
        // particular, parallel parses never contend on the test log.
        Self {
            storage: salsa::Storage::new(None),
            events: None,
        }
    }

    /// A database that records every salsa event into a buffer, drained by
    /// [`Database::take_events`]. Used only by incremental-behavior tests; the
    /// production constructor [`Database::new`] records nothing.
    pub fn with_event_log() -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        let storage = salsa::Storage::new(Some(Box::new(move |event| {
            if let Ok(mut log) = log.lock() {
                log.push(event);
            }
        })));
        Self {
            storage,
            events: Some(events),
        }
    }

    /// Take and clear the recorded salsa events. Returns empty when the database
    /// was not built with [`Database::with_event_log`].
    pub fn take_events(&self) -> Vec<salsa::Event> {
        self.events
            .as_ref()
            .and_then(|events| events.lock().ok())
            .map(|mut log| std::mem::take(&mut *log))
            .unwrap_or_default()
    }
}

#[salsa::db]
impl salsa::Database for Database {}

#[salsa::db]
impl Db for Database {}
