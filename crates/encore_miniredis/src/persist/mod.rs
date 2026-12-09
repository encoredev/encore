//! Keeping a server's data on disk, behind its memory.
//!
//! Memory stays where the data is served from; the disk is written behind it.
//! Every key a command changes is queued (see
//! [`Inner::settle`](crate::db::Inner::settle)), and [`Persistence::persist`] —
//! run periodically, and when the server closes — writes the queued keys'
//! current records as one batch. A key changed many times between two writes
//! is written once. The state is locked only to take snapshots of the keys,
//! which costs the same whatever their size; they are encoded once it is
//! released. Should the process stop between two writes, what changed since
//! the first is lost, and the disk holds the state as of that write.
//!
//! On opening, the databases known by number are read back into memory. The
//! databases mounted by name are not: their keys are read as commands touch
//! them (see [`crate::lazy`]). A key whose TTL ran out while it was on disk is
//! not read, and is deleted from disk on the next write.
//!
//! [`Persistence::checkpoint`] makes a second store holding the data as it is
//! now, sharing the first's files on disk (see [`store`]): what a new server
//! opened on it starts from.

mod codec;
mod store;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::db::{DiskFlush, Inner, RedisDB, SharedState};
use crate::lazy::{Backing, Loaded, LoadedAll};
use store::{Reader, Store};

pub use codec::{DecodeError, DiskDb};

/// A server's on-disk store, and how its data reaches it.
pub struct Persistence {
    dir: PathBuf,
    /// Held for the whole of a write or a checkpoint, so that neither runs
    /// alongside another. `None` once closed, when the store is free for
    /// another server to open.
    store: Mutex<Option<Store>>,
}

impl Persistence {
    /// Opens the store in `dir` — creating it if there is none — and reads the
    /// databases known by number into `inner`, which is from then on queued
    /// for writing. The databases stored by name are read from
    /// [`Self::backing`] as commands touch their keys.
    pub fn open(dir: &Path, inner: &mut Inner) -> crate::Result<Self> {
        let store = Store::open(dir)?;

        let now = inner.effective_now();
        let mut expired: BTreeMap<usize, HashSet<String>> = BTreeMap::new();
        for record in store.records(&DiskDb::numbered_prefix()) {
            let (raw_key, record) = record?;
            let (DiskDb::Numbered(db), key) = codec::parse_record_key(&raw_key)? else {
                return Err(DecodeError("a named record among the numbered").into());
            };
            if let codec::Decoded::Expired =
                codec::decode_into(inner.db_mut(db), &key, &record, now)?
            {
                expired.entry(db).or_default().insert(key);
            }
        }

        // What was read is on disk already; only what expired needs writing.
        for db in inner.dbs.values_mut() {
            db.take_changed();
        }
        inner.unpersisted = Some(expired);

        Ok(Persistence {
            dir: dir.to_owned(),
            store: Mutex::new(Some(store)),
        })
    }

    /// Where the keys of mounted databases are read from: the store as it is
    /// open now. A reopened store needs a new one.
    pub fn backing(&self) -> crate::Result<Arc<dyn Backing>> {
        let store = self.store.lock().unwrap();
        Ok(Arc::new(DiskBacking(open_store(&store)?.reader())))
    }

    /// Writes the keys of `state` changed since the last write.
    ///
    /// On failure the keys stay queued, to be written by the next call.
    pub fn persist(&self, state: &SharedState) -> crate::Result<()> {
        let store = self.store.lock().unwrap();
        self.persist_locked(open_store(&store)?, state)
    }

    /// Writes what `state` changed since the last write, and closes the
    /// store, freeing it for another server. Closed even if the write fails,
    /// when what it was to write is lost.
    pub fn close(&self, state: &SharedState) -> crate::Result<()> {
        let Some(store) = self.store.lock().unwrap().take() else {
            return Ok(());
        };
        self.persist_locked(&store, state)
    }

    /// Opens the store again after [`Self::close`], for a server restarted
    /// with the data it had. That is the data on disk, but for what the
    /// close failed to write — which is queued still, to write next.
    pub fn reopen(&self) -> crate::Result<()> {
        let mut store = self.store.lock().unwrap();
        if store.is_none() {
            *store = Some(Store::open(&self.dir)?);
        }
        Ok(())
    }

    /// Makes `dest` a store holding the data of `state` as it is now, sharing
    /// this one's files on disk. A server opened on `dest` starts from it.
    /// `dest` must not exist.
    ///
    /// "Now" is when the keys to write are taken, under the state's lock: the
    /// store is held from then until the files are copied, so nothing is
    /// written to it in between, and the checkpoint is the state exactly as
    /// it was at that moment.
    pub fn checkpoint(&self, state: &SharedState, dest: &Path) -> crate::Result<()> {
        let store = self.store.lock().unwrap();
        let store = open_store(&store)?;
        self.persist_locked(store, state)?;
        store.checkpoint(dest)?;
        Ok(())
    }

    fn persist_locked(&self, store: &Store, state: &SharedState) -> crate::Result<()> {
        // Under the lock, only what it takes to snapshot the keys; their
        // values are encoded once it is released. Until they are written,
        // they are in flight: changed, and not on disk yet. So is a FLUSHALL
        // since the last write, which this one carries out.
        let (snapshots, wipe) = {
            let mut inner = state.lock();
            let Some(queued) = inner.unpersisted.as_mut().map(std::mem::take) else {
                return Ok(());
            };
            let wipe = inner.disk_flush == DiskFlush::Queued;
            if wipe {
                inner.disk_flush = DiskFlush::Writing;
            }
            let snapshots: Vec<(Vec<u8>, Option<codec::Snapshot>)> = queued
                .iter()
                .flat_map(|(&idx, keys)| {
                    let db = inner.db(idx);
                    let disk = match inner.mounted.get(&idx) {
                        Some(name) => DiskDb::Named(name.clone()),
                        None => DiskDb::Numbered(idx),
                    };
                    keys.iter()
                        .map(move |key| (disk.record_key(key), codec::Snapshot::take(db, key)))
                })
                .collect();
            inner.inflight = queued;
            (snapshots, wipe)
        };
        let writes: Vec<store::Write> = snapshots
            .into_iter()
            .map(|(key, snapshot)| (key, snapshot.map(|s| s.encode())))
            .collect();

        let written = store.write(writes, wipe);
        let mut inner = state.lock();
        let inflight = std::mem::take(&mut inner.inflight);
        if wipe && inner.disk_flush == DiskFlush::Writing {
            // Done, or to do again; unless another FLUSHALL has queued one
            // since, which this write is no substitute for.
            inner.disk_flush = match written {
                Ok(()) => DiskFlush::None,
                Err(_) => DiskFlush::Queued,
            };
        }
        if let Err(e) = written {
            // Queue them again — behind any changed since, which are no
            // different to write.
            if let Some(unpersisted) = &mut inner.unpersisted {
                for (idx, keys) in inflight {
                    unpersisted.entry(idx).or_default().extend(keys);
                }
            }
            return Err(e.into());
        }
        // On disk now, so what a persistent database could not drop from
        // memory before, it can.
        inner.evict();
        Ok(())
    }
}

/// Reads the keys of mounted databases from the store.
struct DiskBacking(Reader);

impl std::fmt::Debug for DiskBacking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DiskBacking")
    }
}

impl Backing for DiskBacking {
    fn load(
        &self,
        name: &str,
        key: &str,
        db: &mut RedisDB,
        now: SystemTime,
    ) -> Result<Loaded, String> {
        let disk = DiskDb::Named(name.to_owned());
        let Some(record) = self
            .0
            .get(&disk.record_key(key))
            .map_err(|e| e.to_string())?
        else {
            return Ok(Loaded::Missing);
        };
        match codec::decode_into(db, key, &record, now).map_err(|e| e.to_string())? {
            codec::Decoded::Stored => Ok(Loaded::Stored),
            codec::Decoded::Expired => Ok(Loaded::Expired),
        }
    }

    fn load_all(
        &self,
        name: &str,
        db: &mut RedisDB,
        skip: &HashSet<String>,
        now: SystemTime,
    ) -> Result<LoadedAll, String> {
        let disk = DiskDb::Named(name.to_owned());
        let mut loaded = LoadedAll::default();
        for record in self.0.records(&disk.prefix()) {
            let (raw_key, record) = record.map_err(|e| e.to_string())?;
            let (_, key) = codec::parse_record_key(&raw_key).map_err(|e| e.to_string())?;
            if db.keys.contains_key(&key) || skip.contains(&key) {
                continue;
            }
            match codec::decode_into(db, &key, &record, now).map_err(|e| e.to_string())? {
                codec::Decoded::Stored => loaded.stored.push(key),
                codec::Decoded::Expired => loaded.expired.push(key),
            }
        }
        Ok(loaded)
    }
}

fn open_store(store: &Option<Store>) -> crate::Result<&Store> {
    store
        .as_ref()
        .ok_or_else(|| "the server is closed: its store is not open".into())
}
