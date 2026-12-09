//! A map of transient per-key locks (port of `gcsutil/transient_lock_map.go`).
//!
//! Mutexes are not retained after they are released, so this is well suited to a
//! very large key space (here, `bucket/object`). The refcount is maintained
//! under the map mutex so a lock is never evicted while another caller is
//! waiting on it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Mutex as AsyncMutex;

use super::error::Result;

/// The lock key for a `bucket`/`filename` pair (port of `lockName`).
pub(crate) fn lock_name(bucket: &str, filename: &str) -> String {
    format!("{bucket}/{filename}")
}

struct Entry {
    lock: AsyncMutex<()>,
    /// Number of callers currently holding or waiting on this entry. Only ever
    /// mutated while holding the map mutex, which also provides its memory
    /// synchronization.
    refcount: AtomicI64,
}

#[derive(Default)]
pub struct TransientLockMap {
    locks: Mutex<HashMap<String, Arc<Entry>>>,
}

impl std::fmt::Debug for TransientLockMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransientLockMap").finish_non_exhaustive()
    }
}

impl TransientLockMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs `f` while holding the lock for `key`, serializing concurrent
    /// operations on the same key (port of `TransientLockMap.Run`).
    pub async fn run<F, Fut, T>(&self, key: &str, f: F) -> Result<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        // Acquire (or create) the entry and bump its refcount under the map
        // lock, before releasing the map lock to await on the key.
        let entry = {
            let mut locks = self.locks.lock().unwrap();
            let entry = locks
                .entry(key.to_string())
                .or_insert_with(|| {
                    Arc::new(Entry {
                        lock: AsyncMutex::new(()),
                        refcount: AtomicI64::new(0),
                    })
                })
                .clone();
            entry.refcount.fetch_add(1, Ordering::Relaxed);
            entry
        };

        let guard = entry.lock.lock().await;
        let result = f().await;
        drop(guard);

        // Decrement and evict if we were the last holder, all under the map lock.
        {
            let mut locks = self.locks.lock().unwrap();
            if entry.refcount.fetch_sub(1, Ordering::Relaxed) == 1 {
                locks.remove(key);
            }
        }

        result
    }
}
