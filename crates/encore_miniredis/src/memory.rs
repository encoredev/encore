//! Bounding the memory a server's data takes up.
//!
//! What a key takes up is estimated, not measured: from the sizes of its
//! elements, of which a large collection has only a sample counted — as Redis
//! does for `MEMORY USAGE` — so that estimating a key after a write costs the
//! same whatever its size. A key is estimated again each time it changes.
//!
//! When the estimates add up to more than the limit, the keys written least
//! recently are evicted until they no longer do (see
//! [`Inner::evict`](crate::db::Inner::evict)). Recency is that of writes: a key
//! only read is no more recent for it, though one read in from disk is.
//!
//! A persistent database's keys are never evicted. On a server kept on disk,
//! one already written there is dropped from memory instead, to be read in
//! again when next touched (see [`crate::lazy`]), so a persistent database
//! fits within the limit too. On a server kept in memory only, its keys are
//! [protected](MemoryLimit::protect): never evicted, and still counted — data
//! that must be kept may take that server over its limit, but nothing else is
//! then kept.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::db::RedisDB;
use crate::types::KeyType;

/// How many elements of a collection are counted before the rest are assumed
/// to be like them.
const SAMPLES: usize = 64;

/// What a database key is known by across the server's databases.
type DbKey = (usize, String);

/// A server's memory limit, and what its data is estimated to take up.
#[derive(Debug)]
pub struct MemoryLimit {
    max: u64,
    /// The databases whose keys are never evicted.
    protected: HashSet<usize>,
    used: u64,
    sizes: HashMap<DbKey, u64>,
    /// When each evictable key was last written, and the keys by that.
    written: HashMap<DbKey, u64>,
    by_age: BTreeMap<u64, DbKey>,
    clock: u64,
}

impl MemoryLimit {
    /// A limit of `max` bytes.
    pub fn new(max: u64) -> Self {
        MemoryLimit {
            max,
            protected: HashSet::new(),
            used: 0,
            sizes: HashMap::new(),
            written: HashMap::new(),
            by_age: BTreeMap::new(),
            clock: 0,
        }
    }

    pub fn max(&self) -> u64 {
        self.max
    }

    /// What the data is estimated to take up.
    pub fn used(&self) -> u64 {
        self.used
    }

    /// Records that `key` in database `db` was written and now takes up
    /// `size` bytes, or was deleted if `None`.
    pub fn record(&mut self, db: usize, key: &str, size: Option<u64>) {
        let id = (db, key.to_owned());
        if let Some(age) = self.written.remove(&id) {
            self.by_age.remove(&age);
        }
        match size {
            Some(size) => {
                let old = self.sizes.insert(id.clone(), size).unwrap_or(0);
                self.used = self.used - old + size;
                if !self.protected.contains(&db) {
                    self.clock += 1;
                    self.written.insert(id.clone(), self.clock);
                    self.by_age.insert(self.clock, id);
                }
            }
            None => {
                self.used -= self.sizes.remove(&id).unwrap_or(0);
            }
        }
    }

    /// Whether the data is over the limit.
    pub fn over(&self) -> bool {
        self.used > self.max
    }

    /// The key written least recently after the write numbered `after` (or
    /// of all, if `None`) that may be evicted, with the number of its write:
    /// what to try evicting next, passing that number back to go on past it.
    pub fn oldest_after(&self, after: Option<u64>) -> Option<(u64, DbKey)> {
        use std::ops::Bound::{Excluded, Unbounded};
        let from = after.map_or(Unbounded, Excluded);
        self.by_age
            .range((from, Unbounded))
            .next()
            .map(|(&age, id)| (age, id.clone()))
    }

    /// Never evicts a key of database `db` from now on, including the keys
    /// there already.
    pub fn protect(&mut self, db: usize) {
        if !self.protected.insert(db) {
            return;
        }
        let now_protected: Vec<DbKey> = self
            .written
            .keys()
            .filter(|(key_db, _)| *key_db == db)
            .cloned()
            .collect();
        for id in now_protected {
            if let Some(age) = self.written.remove(&id) {
                self.by_age.remove(&age);
            }
        }
    }
}

/// Estimates what `key` takes up in `db`, in bytes, if it exists.
pub fn estimate_size(db: &RedisDB, key: &str) -> Option<u64> {
    let key_type = *db.keys.get(key)?;
    let key_overhead = 16 + key.len();
    let value_size = match key_type {
        KeyType::String => db.string_keys.get(key).map_or(0, |v| v.len() + 3),
        KeyType::Hash => db.hash_keys.get(key).map_or(0, |h| {
            16 + sampled(h.len(), h.iter().map(|(f, v)| f.len() + v.len() + 16))
        }),
        KeyType::List => db
            .list_keys
            .get(key)
            .map_or(0, |l| 16 + sampled(l.len(), l.iter().map(|v| v.len() + 16))),
        KeyType::Set => db
            .set_keys
            .get(key)
            .map_or(0, |s| 16 + sampled(s.len(), s.iter().map(|m| m.len() + 16))),
        KeyType::SortedSet => db.sorted_set_keys.get(key).map_or(0, |ss| {
            16 + sampled(ss.scores.len(), ss.scores.keys().map(|m| m.len() + 32))
        }),
        KeyType::Stream => db.stream_keys.get(key).map_or(0, |s| {
            64 + sampled(
                s.entries.len(),
                s.entries
                    .iter()
                    .map(|e| e.id.len() + e.values.iter().map(|v| v.len() + 16).sum::<usize>()),
            ) + s
                .groups
                .values()
                .map(|g| 64 + g.pending.len() * 48)
                .sum::<usize>()
        }),
        // 16384 registers + overhead
        KeyType::HyperLogLog => 16384 + 24,
    };
    Some((key_overhead + value_size) as u64)
}

/// The sum of the `len` sizes in `sizes`, counting only the first
/// [`SAMPLES`] and taking the rest to be their average.
fn sampled(len: usize, sizes: impl Iterator<Item = usize>) -> usize {
    let (count, sum) = sizes
        .take(SAMPLES)
        .fold((0, 0), |(count, sum), size| (count + 1, sum + size));
    (sum * len).checked_div(count).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key to evict next, if the data is over the limit and there is one
    /// that may be.
    fn next_eviction(limit: &MemoryLimit) -> Option<DbKey> {
        if !limit.over() {
            return None;
        }
        limit.oldest_after(None).map(|(_, id)| id)
    }

    #[test]
    fn evicts_the_least_recently_written_key_once_over() {
        let mut limit = MemoryLimit::new(100);
        limit.record(0, "a", Some(40));
        limit.record(1, "b", Some(40));
        assert_eq!(next_eviction(&limit), None);

        limit.record(0, "a", Some(50));
        assert_eq!(limit.used(), 90);
        limit.record(0, "c", Some(20));
        assert_eq!(next_eviction(&limit), Some((1, "b".to_owned())));

        limit.record(1, "b", None);
        assert_eq!(limit.used(), 70);
        assert_eq!(next_eviction(&limit), None);
    }

    #[test]
    fn protected_keys_count_but_are_never_evicted() {
        let mut limit = MemoryLimit::new(100);
        limit.protect(1);
        limit.record(1, "row", Some(150));
        assert_eq!(limit.used(), 150);
        assert_eq!(next_eviction(&limit), None);

        limit.record(0, "cached", Some(10));
        assert_eq!(next_eviction(&limit), Some((0, "cached".to_owned())));
    }

    #[test]
    fn keys_protected_later_are_no_longer_evicted() {
        let mut limit = MemoryLimit::new(100);
        limit.record(1, "row", Some(80));
        limit.record(0, "cached", Some(10));
        limit.protect(1);
        limit.record(0, "more", Some(20));
        assert_eq!(next_eviction(&limit), Some((0, "cached".to_owned())));
        limit.record(0, "more", Some(30));
        limit.record(0, "cached", None);
        assert_eq!(next_eviction(&limit), Some((0, "more".to_owned())));
    }

    #[test]
    fn a_large_collection_is_estimated_from_a_sample() {
        assert_eq!(sampled(1000, std::iter::repeat_n(10, 1000)), 10_000);
        assert_eq!(sampled(10, std::iter::repeat_n(7, 10)), 70);
        assert_eq!(sampled(0, std::iter::empty()), 0);
    }
}
