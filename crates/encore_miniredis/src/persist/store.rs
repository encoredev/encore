//! The on-disk store: one `lsm-tree` LSM tree in a directory of its own.
//!
//! The tree has no write-ahead log, and needs none: what has not been written
//! to it yet is still in the server's memory, queued to be. Each write is one
//! batch, flushed to a table of its own before it returns, so what is on disk
//! is always the state as of the end of some write — never part of one.
//!
//! Nothing runs in the background. Flushing and compaction happen in
//! [`Store::write`], on the caller's thread, which is what lets
//! [`Store::checkpoint`] know that no file is being written while it copies.
//!
//! # Checkpoints
//!
//! A checkpoint is a second store, in a directory of its own, holding what
//! this one does. It shares this one's files rather than copying them: the
//! table and blob files are hard-linked, and only the small version files are
//! copied. That is safe because of how `lsm-tree` (3.1, whose version is pinned
//! for it) treats its files:
//!
//! - A table or blob file is never changed once written. Compaction writes new
//!   files and deletes old ones, and deleting one store's link leaves the
//!   other's.
//! - The version files *are* rewritten in place (a version file is created
//!   with `File::create`, which truncates one already there), so they are
//!   copied, never linked.
//! - Opening a store deletes the files its current version does not list, so
//!   linking more than that version needs is harmless: the checkpoint drops
//!   them the first time it is opened — before it writes anything.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lsm_tree::compaction::Leveled;
use lsm_tree::{AbstractTree, AnyTree, Config, Guard, SeqNo, SequenceNumberCounter};

/// The file a server holds locked for as long as it has the store open. Not
/// one of `lsm-tree`'s, which takes nothing in the directory's root for its
/// own but `current` and the version files (`v` and a number).
const LOCK_FILE: &str = "LOCK";
/// The file naming the current version, which holds its id first.
const CURRENT_VERSION_FILE: &str = "current";
/// The directories of the files a version lists.
const DATA_DIRS: [&str; 2] = ["tables", "blobs"];

/// The size compaction aims for a table to be (`Leveled`'s default).
const TABLE_TARGET_SIZE: u64 = 64 * 1024 * 1024;

/// A key's record to write, or `None` to delete the key.
pub type Write = (Vec<u8>, Option<Vec<u8>>);

pub struct Store {
    dir: PathBuf,
    tree: AnyTree,
    seqno: SequenceNumberCounter,
    visible_seqno: SequenceNumberCounter,
    /// Locked, so that no other server opens the store while this one has it:
    /// `lsm-tree` does nothing to stop two writing to one directory. Last,
    /// so that it is let go of once the tree is.
    _lock: Lock,
}

/// The store's lock, unlocked when dropped rather than only closed.
///
/// A lock is held for as long as any descriptor of its file is open, and a
/// process spawned while the store is open starts with a copy of every
/// descriptor its parent has, which it keeps until it executes its program.
/// Closed alone, the store would stay locked that long after its server
/// stopped, and a server started on it meanwhile be refused. Unlocked, it
/// is free at once, whatever copies there are.
struct Lock(fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl Store {
    /// Opens the store in `dir`, creating it if there is none. Fails if
    /// another server has it open.
    pub fn open(dir: &Path) -> crate::Result<Self> {
        fs::create_dir_all(dir)?;
        let lock = fs::File::create(dir.join(LOCK_FILE))?;
        if let Err(e) = lock.try_lock() {
            return Err(match e {
                fs::TryLockError::WouldBlock => {
                    format!("{} is in use by another server", dir.display()).into()
                }
                fs::TryLockError::Error(e) => e.into(),
            });
        }

        let seqno = SequenceNumberCounter::default();
        let visible_seqno = SequenceNumberCounter::default();
        let tree = Config::new(dir, seqno.clone(), visible_seqno.clone()).open()?;

        // The counters live with the caller, not in the tree: carry on from
        // the highest number the tree has.
        if let Some(highest) = tree.get_highest_seqno() {
            seqno.fetch_max(highest + 1);
            visible_seqno.fetch_max(highest + 1);
        }

        Ok(Store {
            dir: dir.to_owned(),
            tree,
            seqno,
            visible_seqno,
            _lock: Lock(lock),
        })
    }

    /// Every record whose key starts with `prefix`, as `(key, record)`, in
    /// key order.
    pub fn records(
        &self,
        prefix: &[u8],
    ) -> impl Iterator<Item = lsm_tree::Result<(Vec<u8>, Vec<u8>)>> + '_ {
        self.reader().records(prefix)
    }

    /// A reader of the store, for reading alongside writes: the tree takes
    /// both at once, and needs no lock of the store's for it.
    pub fn reader(&self) -> Reader {
        Reader(self.tree.clone())
    }

    /// Writes `writes` as one batch: all of them are on disk once this
    /// returns, or, if it fails, none of them are. With `wipe`, the batch
    /// also deletes every record it does not write.
    pub fn write(&self, mut writes: Vec<Write>, wipe: bool) -> lsm_tree::Result<()> {
        if wipe {
            let written: std::collections::HashSet<Vec<u8>> =
                writes.iter().map(|(key, _)| key.clone()).collect();
            for record in self.reader().records(&[]) {
                let (key, _) = record?;
                if !written.contains(&key) {
                    writes.push((key, None));
                }
            }
        }
        if writes.is_empty() {
            return Ok(());
        }

        let batch = self.seqno.next();
        for (key, record) in writes {
            match record {
                Some(record) => {
                    self.tree.insert(key, record, batch);
                }
                None => {
                    self.tree.remove(key, batch);
                }
            }
        }
        self.visible_seqno.fetch_max(batch + 1);

        let lock = self.tree.get_flush_lock();
        self.tree.rotate_memtable();
        self.tree.flush(&lock, self.visible_seqno.get())?;
        drop(lock);

        // A no-op unless a level has outgrown its share.
        let strategy = Leveled::default().with_table_target_size(TABLE_TARGET_SIZE);
        self.tree
            .compact(Arc::new(strategy), self.visible_seqno.get())?;

        // Tables whose keys no other table's overlap — as when keys only ever
        // grow, like a counter's or a timestamp's — are moved down a level as
        // they are, not merged: one more file for every write. Merge them all
        // once there are many more than the data needs.
        let needed = self.tree.disk_space() / TABLE_TARGET_SIZE + 1;
        if self.tree.table_count() as u64 > 4 * needed + 16 {
            self.tree
                .major_compact(TABLE_TARGET_SIZE, self.visible_seqno.get())?;
        }
        Ok(())
    }

    /// Makes `dest` a store holding what this one does, sharing its files
    /// (see the [module docs](self)). `dest` must not exist; it is created
    /// whole or not at all.
    ///
    /// Must not run alongside [`Self::write`]: the caller holds the store
    /// exclusively for both.
    pub fn checkpoint(&self, dest: &Path) -> io::Result<()> {
        if dest.exists() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists", dest.display()),
            ));
        }
        let parent = dest.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;

        // Build it beside its destination, then move it there in one step.
        let staging = staging_dir(parent)?;
        let built = self.checkpoint_into(&staging).and_then(|()| {
            fs::rename(&staging, dest)?;
            sync_dir(parent)
        });
        if built.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        built
    }

    fn checkpoint_into(&self, dest: &Path) -> io::Result<()> {
        let current = fs::read(self.dir.join(CURRENT_VERSION_FILE))?;
        let version_id = current
            .get(..8)
            .map(|id| u64::from_le_bytes(id.try_into().unwrap()))
            .ok_or_else(|| io::Error::other("the current-version file is too short"))?;
        let version_file = format!("v{version_id}");

        for dir in DATA_DIRS {
            let from = self.dir.join(dir);
            if !from.exists() {
                continue;
            }
            let to = dest.join(dir);
            fs::create_dir(&to)?;
            for entry in fs::read_dir(&from)? {
                let entry = entry?;
                // Only the store's own files, which are regular ones. Not
                // what a symlink points at — copying one where it cannot be
                // linked would take in whatever file it names — nor a
                // directory, which no version lists.
                if !entry.file_type()?.is_file() {
                    continue;
                }
                match link_or_copy(&entry.path(), &to.join(entry.file_name())) {
                    // Deleted since it was listed: not one the version needs.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    other => other?,
                }
            }
            sync_dir(&to)?;
        }

        // The version last: once it is there, so is everything it lists.
        fs::copy(self.dir.join(&version_file), dest.join(&version_file))?;
        fs::write(dest.join(CURRENT_VERSION_FILE), current)?;
        // Opened to write: Windows refuses to flush a read-only handle's
        // file (`Access is denied`).
        for file in [version_file.as_str(), CURRENT_VERSION_FILE] {
            fs::OpenOptions::new()
                .write(true)
                .open(dest.join(file))?
                .sync_all()?;
        }
        sync_dir(dest)
    }
}

/// Hard-links `from` at `to`, or copies it where the two cannot share a file
/// (another file system, or one without hard links).
fn link_or_copy(from: &Path, to: &Path) -> io::Result<()> {
    match fs::hard_link(from, to) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(e),
        Err(_) => fs::copy(from, to).map(|_| ()),
    }
}

/// A new, empty directory in `parent`, named so as not to be mistaken for a
/// store.
fn staging_dir(parent: &Path) -> io::Result<PathBuf> {
    for _ in 0..16 {
        let path = parent.join(format!(".checkpoint-{:016x}", rand::random::<u64>()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other("could not pick a staging directory name"))
}

/// Makes the entries of `dir` durable. Directories cannot be synced on
/// Windows, where there is nothing to do.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Reads a [`Store`]'s records (see [`Store::reader`]).
pub struct Reader(AnyTree);

impl Reader {
    /// The record under `key`, if there is one.
    pub fn get(&self, key: &[u8]) -> lsm_tree::Result<Option<Vec<u8>>> {
        Ok(self.0.get(key, SeqNo::MAX)?.map(|value| value.to_vec()))
    }

    /// Every record whose key starts with `prefix`, as `(key, record)`, in
    /// key order.
    pub fn records(
        &self,
        prefix: &[u8],
    ) -> impl Iterator<Item = lsm_tree::Result<(Vec<u8>, Vec<u8>)>> + use<> {
        self.0.prefix(prefix, SeqNo::MAX, None).map(|item| {
            let (key, value) = item.into_inner()?;
            Ok((key.to_vec(), value.to_vec()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy of the lock's descriptor, as a process spawned while the store
    /// was open has until it executes its program, does not keep the store
    /// from the next server.
    #[test]
    fn a_closed_store_is_free_whatever_copies_its_lock_has() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let copy = store._lock.0.try_clone().unwrap();
        drop(store);
        Store::open(dir.path()).unwrap();
        drop(copy);
    }
}
