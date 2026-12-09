//! Reading a database's keys from disk as commands touch them.
//!
//! A database mounted on a server kept on disk is not read into memory when
//! it is mounted. Before each command runs, the keys it touches (see
//! [`crate::keyspec`]) are read in from disk if they are not in memory
//! already; a command that touches every key of a database, like `KEYS`, has
//! the whole database read in. The command then runs on memory as any other.
//!
//! What is read is the disk's version of a key only if memory has none of its
//! own: a key that is in memory, or that was changed — deleted included —
//! and not yet written back, is as memory has it.
//!
//! # Pins
//!
//! The keys a command touches are pinned for as long as it runs, from before
//! they are read in to after it is done: none is evicted in between, so a
//! command never finds a key it just read in gone again. A blocking command
//! holds its pins for as long as it waits.
//!
//! # Dropping keys from memory
//!
//! What lets a persistent database fit within the memory limit: its keys are
//! never deleted to make room, but one already on disk can be dropped from
//! memory, to be read in again when next touched (see
//! [`Inner::evict`](crate::db::Inner::evict)).

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::SystemTime;

use crate::db::{RedisDB, SharedState};
use crate::keyspec::{self, Touches};

/// Where the keys of mounted databases are read from.
pub trait Backing: Send + Sync + std::fmt::Debug {
    /// Reads `key` of the database stored as `name` into `db`.
    fn load(
        &self,
        name: &str,
        key: &str,
        db: &mut RedisDB,
        now: SystemTime,
    ) -> Result<Loaded, String>;

    /// Reads every key of the database stored as `name` into `db`, but those
    /// `db` has already and those in `skip`.
    fn load_all(
        &self,
        name: &str,
        db: &mut RedisDB,
        skip: &HashSet<String>,
        now: SystemTime,
    ) -> Result<LoadedAll, String>;
}

/// What reading a key found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loaded {
    /// The key, now in the database.
    Stored,
    /// The key, whose TTL ran out while it was on disk.
    Expired,
    /// No such key.
    Missing,
}

/// What reading a whole database found.
#[derive(Debug, Default)]
pub struct LoadedAll {
    /// The keys now in the database.
    pub stored: Vec<String>,
    /// The keys whose TTLs ran out while they were on disk.
    pub expired: Vec<String>,
}

/// The keys and databases that commands running now touch, which are not
/// evicted meanwhile. Counted, as two commands may touch one key.
#[derive(Debug, Default)]
pub struct Pins {
    keys: HashMap<(usize, String), usize>,
    dbs: HashMap<usize, usize>,
    every_db: usize,
}

impl Pins {
    pub fn pin(&mut self, touches: &Touches) {
        for key in &touches.keys {
            *self.keys.entry(key.clone()).or_default() += 1;
        }
        for &db in &touches.dbs {
            *self.dbs.entry(db).or_default() += 1;
        }
        if touches.every_db {
            self.every_db += 1;
        }
    }

    pub fn unpin(&mut self, touches: &Touches) {
        for key in &touches.keys {
            if let Some(count) = self.keys.get_mut(key) {
                *count -= 1;
                if *count == 0 {
                    self.keys.remove(key);
                }
            }
        }
        for db in &touches.dbs {
            if let Some(count) = self.dbs.get_mut(db) {
                *count -= 1;
                if *count == 0 {
                    self.dbs.remove(db);
                }
            }
        }
        if touches.every_db {
            self.every_db -= 1;
        }
    }

    /// Whether `key` of database `db` may not be evicted.
    pub fn holds(&self, db: usize, key: &str) -> bool {
        self.every_db > 0
            || self.dbs.contains_key(&db)
            || self.keys.contains_key(&(db, key.to_owned()))
    }
}

/// The keys a command touches, read in and pinned until this is dropped.
#[must_use = "the keys are unpinned when this is dropped"]
pub struct Prepared {
    state: Option<Arc<SharedState>>,
    touches: Touches,
}

impl Drop for Prepared {
    fn drop(&mut self) {
        let Some(state) = self.state.take() else {
            return;
        };
        let mut inner = state.lock();
        inner.pins.unpin(&self.touches);
        // What was pinned may be evicted now, if there is call to.
        inner.evict();
    }
}

/// Reads in and pins what `cmd` with `args`, run in database `db`, touches.
/// The error is the one to reply with.
pub fn prepare(
    state: &Arc<SharedState>,
    db: usize,
    cmd: &str,
    args: &[Vec<u8>],
) -> Result<Prepared, String> {
    if !state.is_lazy() {
        return Ok(Prepared {
            state: None,
            touches: Touches::default(),
        });
    }
    prepare_touches(state, keyspec::touches(cmd, args, db))
}

/// [`prepare`], for touches already known.
pub fn prepare_touches(state: &Arc<SharedState>, touches: Touches) -> Result<Prepared, String> {
    if touches.is_empty() || !state.is_lazy() {
        return Ok(Prepared {
            state: None,
            touches,
        });
    }
    let mut inner = state.lock();
    // Pinned before they are read, so that nothing read is evicted to make
    // room for the rest.
    inner.pins.pin(&touches);
    if let Err(e) = inner.fault_in(&touches) {
        inner.pins.unpin(&touches);
        return Err(format!("ERR failed to read from disk: {e}"));
    }
    Ok(Prepared {
        state: Some(Arc::clone(state)),
        touches,
    })
}
