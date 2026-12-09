use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::sync::{Notify, broadcast};

use crate::hll::HyperLogLog;
use crate::keyspec::Touches;
use crate::lazy::{Backing, Loaded, Pins};
use crate::memory::{MemoryLimit, estimate_size};
use crate::tracked::{Tracked, TrackedShared};
use crate::types::{KeyType, SortedSet, Stream};

/// A single numbered Redis database.
///
/// Every map holding a key's data is [`Tracked`], so what a command changed is
/// known afterwards without the command saying so (see [`Inner::settle`]).
#[derive(Clone, Debug)]
pub struct RedisDB {
    /// Master map: key name -> type tag.
    pub keys: Tracked<KeyType>,
    /// String values.
    pub string_keys: TrackedShared<Vec<u8>>,
    /// Hash values: key -> (field -> value).
    pub hash_keys: TrackedShared<HashMap<String, Vec<u8>>>,
    /// List values.
    pub list_keys: TrackedShared<VecDeque<Vec<u8>>>,
    /// Set values.
    pub set_keys: TrackedShared<HashSet<String>>,
    /// Sorted set values.
    pub sorted_set_keys: TrackedShared<SortedSet>,
    /// Stream values.
    pub stream_keys: TrackedShared<Stream>,
    /// HyperLogLog values.
    pub hll_keys: TrackedShared<HyperLogLog>,
    /// When keys expire, in Unix milliseconds as Redis keeps it. Private, as
    /// is `field_expires`, so that `deadlines` stays in step with both.
    expires: Tracked<i64>,
    /// When hash fields expire: key -> (field -> deadline).
    field_expires: TrackedShared<HashMap<String, i64>>,
    /// Every deadline in `expires` and `field_expires`, soonest first, as
    /// (deadline, key, field): [`Self::expire_due`] takes what is due off the
    /// front instead of looking through every key with a TTL.
    deadlines: BTreeSet<(i64, String, Option<String>)>,
    /// Key versions (bumped on every mutation, used by WATCH).
    pub key_version: HashMap<String, u64>,
    /// Last-recently-used timestamps.
    pub lru: HashMap<String, SystemTime>,
}

impl Default for RedisDB {
    fn default() -> Self {
        Self::new()
    }
}

impl RedisDB {
    pub fn new() -> Self {
        RedisDB {
            keys: Tracked::default(),
            string_keys: TrackedShared::default(),
            hash_keys: TrackedShared::default(),
            list_keys: TrackedShared::default(),
            set_keys: TrackedShared::default(),
            sorted_set_keys: TrackedShared::default(),
            stream_keys: TrackedShared::default(),
            hll_keys: TrackedShared::default(),
            expires: Tracked::default(),
            field_expires: TrackedShared::default(),
            deadlines: BTreeSet::new(),
            key_version: HashMap::new(),
            lru: HashMap::new(),
        }
    }

    /// Check if a key exists (also updates LRU).
    pub fn exists(&mut self, key: &str, now: SystemTime) -> bool {
        if self.keys.contains_key(key) {
            self.lru.insert(key.to_owned(), now);
            true
        } else {
            false
        }
    }

    /// Get the type of a key, or None.
    pub fn key_type(&self, key: &str) -> Option<KeyType> {
        self.keys.get(key).copied()
    }

    /// Increment the key version and update LRU.
    pub fn incr_version(&mut self, key: &str, now: SystemTime) {
        self.lru.insert(key.to_owned(), now);
        let v = self.key_version.entry(key.to_owned()).or_insert(0);
        *v += 1;
    }

    /// Delete a key and its data. Returns true if the key existed.
    pub fn del(&mut self, key: &str) -> bool {
        let key_type = match self.keys.remove(key) {
            Some(t) => t,
            None => return false,
        };

        self.lru.remove(key);
        self.unindex(key);
        self.expires.remove(key);
        self.field_expires.remove(key);
        let v = self.key_version.entry(key.to_owned()).or_insert(0);
        *v += 1;

        match key_type {
            KeyType::String => {
                self.string_keys.remove(key);
            }
            KeyType::Hash => {
                self.hash_keys.remove(key);
            }
            KeyType::List => {
                self.list_keys.remove(key);
            }
            KeyType::Set => {
                self.set_keys.remove(key);
            }
            KeyType::SortedSet => {
                self.sorted_set_keys.remove(key);
            }
            KeyType::Stream => {
                self.stream_keys.remove(key);
            }
            KeyType::HyperLogLog => {
                self.hll_keys.remove(key);
            }
        }

        true
    }

    /// Delete a key without removing its TTL (used by string_set etc.).
    pub fn del_keep_ttl(&mut self, key: &str) {
        let key_type = match self.keys.remove(key) {
            Some(t) => t,
            None => return,
        };

        match key_type {
            KeyType::String => {
                self.string_keys.remove(key);
            }
            KeyType::Hash => {
                self.hash_keys.remove(key);
            }
            KeyType::List => {
                self.list_keys.remove(key);
            }
            KeyType::Set => {
                self.set_keys.remove(key);
            }
            KeyType::SortedSet => {
                self.sorted_set_keys.remove(key);
            }
            KeyType::Stream => {
                self.stream_keys.remove(key);
            }
            KeyType::HyperLogLog => {
                self.hll_keys.remove(key);
            }
        }
    }

    /// GET: returns the value of a string key, or None.
    pub fn string_get(&self, key: &str) -> Option<&Vec<u8>> {
        if self.keys.get(key) != Some(&KeyType::String) {
            return None;
        }
        self.string_keys.get(key)
    }

    /// SET: force-set a string key. Does NOT remove TTL.
    pub fn string_set(&mut self, key: &str, value: Vec<u8>, now: SystemTime) {
        self.del_keep_ttl(key);
        self.keys.insert(key.to_owned(), KeyType::String);
        self.string_keys.insert(key.to_owned(), value);
        self.incr_version(key, now);
    }

    // ── Hash helpers ──────────────────────────────────────────────────

    /// Set hash fields, as HSET does: a field written loses its TTL. Returns
    /// the number of NEW fields added.
    pub fn hash_set(&mut self, key: &str, pairs: &[(String, Vec<u8>)], now: SystemTime) -> i64 {
        let added = self.hash_set_keep_ttl(key, pairs, now);
        self.drop_field_expiries(key, pairs.iter().map(|(field, _)| field));
        added
    }

    /// [`Self::hash_set`], keeping the TTLs of the fields written, as HINCRBY
    /// does.
    pub fn hash_set_keep_ttl(
        &mut self,
        key: &str,
        pairs: &[(String, Vec<u8>)],
        now: SystemTime,
    ) -> i64 {
        self.keys.entry(key.to_owned()).or_insert(KeyType::Hash);
        let hash = self.hash_keys.entry(key.to_owned()).or_default();
        let mut new_count = 0i64;
        for (field, value) in pairs {
            if !hash.contains_key(field) {
                new_count += 1;
            }
            hash.insert(field.clone(), value.clone());
        }
        self.incr_version(key, now);
        new_count
    }

    /// Get a hash field value.
    pub fn hash_get(&self, key: &str, field: &str) -> Option<&Vec<u8>> {
        self.hash_keys.get(key)?.get(field)
    }

    /// Delete hash fields. Returns the number deleted. Removes key if hash becomes empty.
    pub fn hash_del(&mut self, key: &str, fields: &[String], now: SystemTime) -> i64 {
        let hash = match self.hash_keys.get_mut(key) {
            Some(h) => h,
            None => return 0,
        };
        let mut count = 0i64;
        for field in fields {
            if hash.remove(field).is_some() {
                count += 1;
            }
        }
        if hash.is_empty() {
            self.del(key);
            return count;
        }
        self.drop_field_expiries(key, fields);
        self.incr_version(key, now);
        count
    }

    /// Makes `fields` of hash `key` not expire.
    fn drop_field_expiries<'a>(&mut self, key: &str, fields: impl IntoIterator<Item = &'a String>) {
        let Some(expires) = self.field_expires.get_mut(key) else {
            return;
        };
        for field in fields {
            if let Some(when) = expires.remove(field) {
                self.deadlines
                    .remove(&(when, key.to_owned(), Some(field.clone())));
            }
        }
        if expires.is_empty() {
            self.field_expires.remove(key);
        }
    }

    /// Get all hash field names, sorted.
    pub fn hash_fields(&self, key: &str) -> Vec<String> {
        match self.hash_keys.get(key) {
            Some(h) => {
                let mut fields: Vec<String> = h.keys().cloned().collect();
                fields.sort();
                fields
            }
            None => Vec::new(),
        }
    }

    /// Get all hash values in field-sorted order.
    pub fn hash_values(&self, key: &str) -> Vec<Vec<u8>> {
        let fields = self.hash_fields(key);
        let hash = match self.hash_keys.get(key) {
            Some(h) => h,
            None => return Vec::new(),
        };
        fields.iter().filter_map(|f| hash.get(f).cloned()).collect()
    }

    // ── List helpers ─────────────────────────────────────────────────

    /// LPUSH: prepend value(s) to a list. Returns new length.
    pub fn list_lpush(&mut self, key: &str, values: &[Vec<u8>], now: SystemTime) -> i64 {
        self.keys.entry(key.to_owned()).or_insert(KeyType::List);
        let list = self.list_keys.entry(key.to_owned()).or_default();
        for v in values {
            list.push_front(v.clone());
        }
        let len = list.len() as i64;
        self.incr_version(key, now);
        len
    }

    /// RPUSH: append value(s) to a list. Returns new length.
    pub fn list_rpush(&mut self, key: &str, values: &[Vec<u8>], now: SystemTime) -> i64 {
        self.keys.entry(key.to_owned()).or_insert(KeyType::List);
        let list = self.list_keys.entry(key.to_owned()).or_default();
        for v in values {
            list.push_back(v.clone());
        }
        let len = list.len() as i64;
        self.incr_version(key, now);
        len
    }

    /// LPOP: remove and return the first element.
    pub fn list_lpop(&mut self, key: &str, now: SystemTime) -> Option<Vec<u8>> {
        let list = self.list_keys.get_mut(key)?;
        let val = list.pop_front()?;
        if list.is_empty() {
            self.del(key);
        } else {
            self.incr_version(key, now);
        }
        Some(val)
    }

    /// RPOP: remove and return the last element.
    pub fn list_rpop(&mut self, key: &str, now: SystemTime) -> Option<Vec<u8>> {
        let list = self.list_keys.get_mut(key)?;
        let val = list.pop_back()?;
        if list.is_empty() {
            self.del(key);
        } else {
            self.incr_version(key, now);
        }
        Some(val)
    }

    // ── Set helpers ──────────────────────────────────────────────────

    /// SADD: add members to a set. Returns count of new members added.
    pub fn set_add(&mut self, key: &str, members: &[String], now: SystemTime) -> i64 {
        self.keys.entry(key.to_owned()).or_insert(KeyType::Set);
        let set = self.set_keys.entry(key.to_owned()).or_default();
        let mut added = 0i64;
        for m in members {
            if set.insert(m.clone()) {
                added += 1;
            }
        }
        self.incr_version(key, now);
        added
    }

    /// SREM: remove members from a set. Returns count removed.
    pub fn set_rem(&mut self, key: &str, members: &[String], now: SystemTime) -> i64 {
        let set = match self.set_keys.get_mut(key) {
            Some(s) => s,
            None => return 0,
        };
        let mut removed = 0i64;
        for m in members {
            if set.remove(m) {
                removed += 1;
            }
        }
        if set.is_empty() {
            self.del(key);
        } else {
            self.incr_version(key, now);
        }
        removed
    }

    /// Get all members of a set, sorted.
    pub fn set_members(&self, key: &str) -> Vec<String> {
        match self.set_keys.get(key) {
            Some(s) => {
                let mut members: Vec<String> = s.iter().cloned().collect();
                members.sort();
                members
            }
            None => Vec::new(),
        }
    }

    /// Check if a member is in a set.
    pub fn set_is_member(&self, key: &str, member: &str) -> bool {
        self.set_keys
            .get(key)
            .map(|s| s.contains(member))
            .unwrap_or(false)
    }

    /// Replace a set entirely (used by set operations like SDIFFSTORE).
    pub fn set_set(&mut self, key: &str, members: HashSet<String>, now: SystemTime) {
        if members.is_empty() {
            return;
        }
        self.del(key);
        self.keys.insert(key.to_owned(), KeyType::Set);
        self.set_keys.insert(key.to_owned(), members);
        self.incr_version(key, now);
    }

    // ── Sorted set helpers ───────────────────────────────────────────

    /// ZADD: add a member with score. Returns true if the member was new.
    pub fn sset_add(&mut self, key: &str, score: f64, member: &str, now: SystemTime) -> bool {
        self.keys
            .entry(key.to_owned())
            .or_insert(KeyType::SortedSet);
        let ss = self.sorted_set_keys.entry(key.to_owned()).or_default();
        let is_new = ss.set(score, member);
        self.incr_version(key, now);
        is_new
    }

    /// Check if a member exists in a sorted set.
    pub fn sset_exists(&self, key: &str, member: &str) -> bool {
        self.sorted_set_keys
            .get(key)
            .map(|ss| ss.exists(member))
            .unwrap_or(false)
    }

    /// Get a member's score.
    pub fn sset_score(&self, key: &str, member: &str) -> Option<f64> {
        self.sorted_set_keys.get(key)?.get(member)
    }

    /// Get cardinality of sorted set.
    pub fn sset_card(&self, key: &str) -> usize {
        self.sorted_set_keys
            .get(key)
            .map(|ss| ss.card())
            .unwrap_or(0)
    }

    /// ZINCRBY: increment member's score. Returns new score.
    pub fn sset_incrby(&mut self, key: &str, member: &str, delta: f64, now: SystemTime) -> f64 {
        self.keys
            .entry(key.to_owned())
            .or_insert(KeyType::SortedSet);
        let ss = self.sorted_set_keys.entry(key.to_owned()).or_default();
        let new_score = ss.incrby(member, delta);
        self.incr_version(key, now);
        new_score
    }

    /// Remove a member from a sorted set. Returns true if it existed.
    pub fn sset_rem(&mut self, key: &str, member: &str, now: SystemTime) -> bool {
        let ss = match self.sorted_set_keys.get_mut(key) {
            Some(ss) => ss,
            None => return false,
        };
        let removed = ss.remove(member);
        if ss.card() == 0 {
            self.del(key);
        } else {
            self.incr_version(key, now);
        }
        removed
    }

    /// Replace a sorted set entirely.
    pub fn sset_set(&mut self, key: &str, ss: SortedSet, now: SystemTime) {
        if ss.card() == 0 {
            self.del(key);
            return;
        }
        self.del(key);
        self.keys.insert(key.to_owned(), KeyType::SortedSet);
        self.sorted_set_keys.insert(key.to_owned(), ss);
        self.incr_version(key, now);
    }

    // ── HyperLogLog helpers ────────────────────────────────────────

    /// PFADD: add items to a HyperLogLog. Returns 1 if any register changed, 0 otherwise.
    pub fn hll_add(&mut self, key: &str, items: &[&str], now: SystemTime) -> i64 {
        self.keys
            .entry(key.to_owned())
            .or_insert(KeyType::HyperLogLog);
        let hll = self.hll_keys.entry(key.to_owned()).or_default();
        let mut changed = false;
        for item in items {
            if hll.add(item.as_bytes()) {
                changed = true;
            }
        }
        self.incr_version(key, now);
        if changed { 1 } else { 0 }
    }

    /// PFCOUNT: count across one or more HLL keys. Returns error if any key is wrong type.
    pub fn hll_count(&self, keys: &[&str]) -> Result<i64, &'static str> {
        if keys.len() == 1 {
            let key = keys[0];
            if let Some(kt) = self.keys.get(key)
                && *kt != KeyType::HyperLogLog
            {
                return Err("WRONGTYPE Key is not a valid HyperLogLog string value.");
            }
            match self.hll_keys.get(key) {
                Some(hll) => Ok(hll.count() as i64),
                None => Ok(0),
            }
        } else {
            // Multiple keys: merge into temporary HLL and count
            let mut merged = HyperLogLog::new();
            for &key in keys {
                if let Some(kt) = self.keys.get(key)
                    && *kt != KeyType::HyperLogLog
                {
                    return Err("WRONGTYPE Key is not a valid HyperLogLog string value.");
                }
                if let Some(hll) = self.hll_keys.get(key) {
                    merged.merge(hll);
                }
            }
            Ok(merged.count() as i64)
        }
    }

    /// PFMERGE: merge source HLLs into dest. keys[0] is dest, rest are sources.
    /// Returns error if any key is wrong type.
    pub fn hll_merge(&mut self, keys: &[&str], now: SystemTime) -> Result<(), &'static str> {
        // Validate all keys first
        for &key in keys {
            if let Some(kt) = self.keys.get(key)
                && *kt != KeyType::HyperLogLog
            {
                return Err("WRONGTYPE Key is not a valid HyperLogLog string value.");
            }
        }

        let dest = keys[0];

        // Collect source HLLs into a merged result
        let mut merged = self.hll_keys.get(dest).cloned().unwrap_or_default();

        for &key in &keys[1..] {
            if let Some(hll) = self.hll_keys.get(key) {
                merged.merge(hll);
            }
        }

        // Store the result
        self.keys.insert(dest.to_owned(), KeyType::HyperLogLog);
        self.hll_keys.insert(dest.to_owned(), merged);
        self.incr_version(dest, now);
        Ok(())
    }

    // ── Key rename helper ────────────────────────────────────────────

    /// Rename a key. Returns false if source doesn't exist.
    pub fn rename(&mut self, from: &str, to: &str, now: SystemTime) -> bool {
        let key_type = match self.keys.remove(from) {
            Some(t) => t,
            None => return false,
        };

        // Remove destination if it exists
        self.del(to);

        // Move the type tag
        self.keys.insert(to.to_owned(), key_type);

        // Move the actual data
        match key_type {
            KeyType::String => {
                if let Some(v) = self.string_keys.remove(from) {
                    self.string_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::Hash => {
                if let Some(v) = self.hash_keys.remove(from) {
                    self.hash_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::List => {
                if let Some(v) = self.list_keys.remove(from) {
                    self.list_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::Set => {
                if let Some(v) = self.set_keys.remove(from) {
                    self.set_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::SortedSet => {
                if let Some(v) = self.sorted_set_keys.remove(from) {
                    self.sorted_set_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::Stream => {
                if let Some(v) = self.stream_keys.remove(from) {
                    self.stream_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::HyperLogLog => {
                if let Some(v) = self.hll_keys.remove(from) {
                    self.hll_keys.insert(to.to_owned(), v);
                }
            }
        }

        if let Some(when) = self.expiry(from) {
            self.persist(from);
            self.set_expiry(to, when);
        }
        self.unindex_fields(from);
        if let Some(fields) = self.field_expires.remove(from) {
            self.set_field_expiries(to, fields);
        }

        // Move LRU
        if let Some(lru) = self.lru.remove(from) {
            self.lru.insert(to.to_owned(), lru);
        }

        // Update versions
        self.incr_version(from, now);
        self.incr_version(to, now);

        true
    }

    /// When `key` expires, if it does.
    pub fn expiry(&self, key: &str) -> Option<i64> {
        self.expires.get(key).copied()
    }

    /// Makes `key` expire at `when`.
    pub fn set_expiry(&mut self, key: &str, when: i64) {
        if let Some(old) = self.expires.insert(key.to_owned(), when) {
            self.deadlines.remove(&(old, key.to_owned(), None));
        }
        self.deadlines.insert((when, key.to_owned(), None));
    }

    /// Makes `key` not expire. Returns whether it was going to.
    pub fn persist(&mut self, key: &str) -> bool {
        let Some(when) = self.expires.remove(key) else {
            return false;
        };
        self.deadlines.remove(&(when, key.to_owned(), None));
        true
    }

    /// When the field `field` of hash `key` expires, if it does.
    pub fn field_expiry(&self, key: &str, field: &str) -> Option<i64> {
        self.field_expires.get(key)?.get(field).copied()
    }

    /// Makes the field `field` of hash `key` expire at `when`.
    pub fn set_field_expiry(&mut self, key: &str, field: &str, when: i64) {
        let old = self
            .field_expires
            .entry(key.to_owned())
            .or_default()
            .insert(field.to_owned(), when);
        if let Some(old) = old {
            self.deadlines
                .remove(&(old, key.to_owned(), Some(field.to_owned())));
        }
        self.deadlines
            .insert((when, key.to_owned(), Some(field.to_owned())));
    }

    /// When the fields of hash `key` expire, by field, shared as
    /// [`TrackedShared::share`] shares a value.
    pub fn share_field_expiries(&self, key: &str) -> Option<Arc<HashMap<String, i64>>> {
        self.field_expires.share(key)
    }

    /// Makes the fields of hash `key` expire when `fields` says.
    pub fn set_field_expiries(&mut self, key: &str, fields: HashMap<String, i64>) {
        self.unindex_fields(key);
        for (field, &when) in &fields {
            self.deadlines
                .insert((when, key.to_owned(), Some(field.clone())));
        }
        self.field_expires.insert(key.to_owned(), fields);
    }

    /// Takes `key`'s deadline and its fields' out of `deadlines`, ahead of
    /// their going from `expires` and `field_expires`.
    fn unindex(&mut self, key: &str) {
        if let Some(&when) = self.expires.get(key) {
            self.deadlines.remove(&(when, key.to_owned(), None));
        }
        self.unindex_fields(key);
    }

    /// Takes the deadlines of `key`'s fields out of `deadlines`, ahead of
    /// their going from `field_expires`.
    fn unindex_fields(&mut self, key: &str) {
        let Some(fields) = self.field_expires.get(key) else {
            return;
        };
        for (field, &when) in fields {
            self.deadlines
                .remove(&(when, key.to_owned(), Some(field.clone())));
        }
    }

    /// Deletes the keys and hash fields whose deadline is `now` (Unix
    /// milliseconds) or earlier.
    pub fn expire_due(&mut self, now: i64) {
        while let Some(due) = self
            .deadlines
            .first()
            .filter(|(when, ..)| *when <= now)
            .cloned()
        {
            self.deadlines.remove(&due);
            match due {
                (_, key, None) => {
                    self.del(&key);
                }
                (_, key, Some(field)) => self.expire_fields(&key, &[field]),
            }
        }
    }

    /// Deletes `fields` of hash `key`, and the hash if that empties it.
    fn expire_fields(&mut self, key: &str, fields: &[String]) {
        self.drop_field_expiries(key, fields);
        if let Some(hash) = self.hash_keys.get_mut(key) {
            for field in fields {
                hash.remove(field);
            }
            if hash.is_empty() {
                self.del(key);
            }
        }
    }

    /// Remove all keys and values.
    pub fn flush(&mut self) {
        self.keys.clear();
        self.string_keys.clear();
        self.hash_keys.clear();
        self.list_keys.clear();
        self.set_keys.clear();
        self.sorted_set_keys.clear();
        self.stream_keys.clear();
        self.hll_keys.clear();
        self.expires.clear();
        self.field_expires.clear();
        self.deadlines.clear();
        self.key_version.clear();
        self.lru.clear();
    }

    /// Deep-copy a key's data (type, value, TTL) within the same DB. Returns true on success.
    pub fn copy_key(&mut self, from: &str, to: &str, now: SystemTime) -> bool {
        let key_type = match self.keys.get(from) {
            Some(t) => *t,
            None => return false,
        };

        self.keys.insert(to.to_owned(), key_type);

        match key_type {
            KeyType::String => {
                if let Some(v) = self.string_keys.get(from).cloned() {
                    self.string_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::Hash => {
                if let Some(v) = self.hash_keys.get(from).cloned() {
                    self.hash_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::List => {
                if let Some(v) = self.list_keys.get(from).cloned() {
                    self.list_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::Set => {
                if let Some(v) = self.set_keys.get(from).cloned() {
                    self.set_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::SortedSet => {
                if let Some(v) = self.sorted_set_keys.get(from).cloned() {
                    self.sorted_set_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::Stream => {
                if let Some(v) = self.stream_keys.get(from).cloned() {
                    self.stream_keys.insert(to.to_owned(), v);
                }
            }
            KeyType::HyperLogLog => {
                if let Some(v) = self.hll_keys.get(from).cloned() {
                    self.hll_keys.insert(to.to_owned(), v);
                }
            }
        }

        if let Some(when) = self.expiry(from) {
            self.set_expiry(to, when);
        }
        if let Some(fields) = self.field_expires.get(from).cloned() {
            self.set_field_expiries(to, fields);
        }

        self.incr_version(to, now);
        true
    }

    /// Drops `key` from memory without deleting it, for a key that is still
    /// where it is kept (see [`crate::lazy`]). Its version stays, so that
    /// `WATCH` sees a change made after it is read in again.
    pub fn unload(&mut self, key: &str) {
        self.keys.remove_untracked(key);
        self.string_keys.remove_untracked(key);
        self.hash_keys.remove_untracked(key);
        self.list_keys.remove_untracked(key);
        self.set_keys.remove_untracked(key);
        self.sorted_set_keys.remove_untracked(key);
        self.stream_keys.remove_untracked(key);
        self.hll_keys.remove_untracked(key);
        self.unindex(key);
        self.expires.remove_untracked(key);
        self.field_expires.remove_untracked(key);
        self.lru.remove(key);
    }

    /// Forgets that `key` changed, for a key just read in from where it is
    /// kept: no change to it.
    pub fn forget_changes(&mut self, key: &str) {
        self.keys.unmark(key);
        self.string_keys.unmark(key);
        self.hash_keys.unmark(key);
        self.list_keys.unmark(key);
        self.set_keys.unmark(key);
        self.sorted_set_keys.unmark(key);
        self.stream_keys.unmark(key);
        self.hll_keys.unmark(key);
        self.expires.unmark(key);
        self.field_expires.unmark(key);
    }

    /// Whether a key has changed since [`Self::take_changed`] last ran.
    pub fn has_changes(&self) -> bool {
        self.keys.has_changes()
            || self.string_keys.has_changes()
            || self.hash_keys.has_changes()
            || self.list_keys.has_changes()
            || self.set_keys.has_changes()
            || self.sorted_set_keys.has_changes()
            || self.stream_keys.has_changes()
            || self.hll_keys.has_changes()
            || self.expires.has_changes()
            || self.field_expires.has_changes()
    }

    /// The keys changed since the last call: written, given or cleared a TTL,
    /// or deleted.
    pub fn take_changed(&mut self) -> HashSet<String> {
        let mut changed = HashSet::new();
        self.keys.drain_changed(&mut changed);
        self.string_keys.drain_changed(&mut changed);
        self.hash_keys.drain_changed(&mut changed);
        self.list_keys.drain_changed(&mut changed);
        self.set_keys.drain_changed(&mut changed);
        self.sorted_set_keys.drain_changed(&mut changed);
        self.stream_keys.drain_changed(&mut changed);
        self.hll_keys.drain_changed(&mut changed);
        self.expires.drain_changed(&mut changed);
        self.field_expires.drain_changed(&mut changed);
        changed
    }

    /// Records every key in `keys` as changed.
    fn mark_changed<'a>(&mut self, keys: impl IntoIterator<Item = &'a String>) {
        for key in keys {
            self.keys.mark(key);
        }
    }

    /// Return all keys, sorted.
    pub fn all_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.keys.keys().cloned().collect();
        keys.sort();
        keys
    }
}

thread_local! {
    /// The time the script or transaction running on this thread started at,
    /// if one is (see [`freeze_clock`]).
    static FROZEN: Cell<Option<SystemTime>> = const { Cell::new(None) };
}

/// Stops the clock at `now` for this thread until the guard is dropped, as
/// Redis's stands still while a script or transaction runs. Both run without
/// yielding the thread, so only their own commands see the clock stopped:
/// they don't expire a key partway through, but another connection's
/// commands, which Redis would hold off until the end, still can. One inside
/// another (a script in a transaction) keeps the outer one's time.
pub fn freeze_clock(now: SystemTime) -> FrozenClock {
    let outer = FROZEN.get();
    FROZEN.set(Some(outer.unwrap_or(now)));
    FrozenClock { outer }
}

/// The clock stopped by [`freeze_clock`], until this is dropped.
pub struct FrozenClock {
    outer: Option<SystemTime>,
}

impl Drop for FrozenClock {
    fn drop(&mut self) {
        FROZEN.set(self.outer);
    }
}

/// `t` in milliseconds since the Unix epoch, negative before it.
pub fn unix_ms(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_millis() as i64,
        Err(before) => -(before.duration().as_millis() as i64),
    }
}

/// The deadline `value` units of `unit_ms` milliseconds after `base_ms`, worked
/// out as Redis does: `None` where Redis finds the expire time invalid.
pub fn expire_deadline(value: i64, unit_ms: i64, base_ms: i64) -> Option<i64> {
    value.checked_mul(unit_ms)?.checked_add(base_ms)
}

/// The inner state shared across all connections.
/// Protected by a `std::sync::Mutex` (never held across .await).
#[derive(Debug)]
pub struct Inner {
    /// The databases, by index. There is no limit to how many: one exists
    /// from when it is first written to, and one never written to reads as
    /// empty.
    pub dbs: BTreeMap<usize, RedisDB>,
    /// Cached Lua scripts: SHA1 hex -> source.
    pub scripts: HashMap<String, String>,
    /// AUTH passwords: username -> password.
    pub passwords: HashMap<String, String>,
    /// Mock time. If None, use real time.
    pub now: Option<SystemTime>,
    /// How far real time has been fast-forwarded (see [`Self::fast_forward`]).
    pub skew: Duration,
    /// Seeded RNG for deterministic tests.
    pub rng: StdRng,
    /// The limit on what the data takes up, if there is one.
    pub memory: Option<MemoryLimit>,
    /// The keys changed since they were last written to disk, by database,
    /// if the state is kept on disk.
    pub unpersisted: Option<BTreeMap<usize, HashSet<String>>>,
    /// The databases mounted by name, by number (see [`Inner::mount`]).
    pub mounted: BTreeMap<usize, String>,
    /// Where the keys of mounted databases not in memory are read from, if the
    /// state is kept on disk (see [`crate::lazy`]).
    pub backing: Option<Arc<dyn Backing>>,
    /// The mounted databases with keys that may be on disk only.
    pub partial: HashSet<usize>,
    /// The mounted databases that are persistent, whose keys are never
    /// evicted: only dropped from memory, once on disk.
    pub persistent: HashSet<usize>,
    /// The keys being written to disk right now, by database: taken from
    /// [`Self::unpersisted`], and not on disk yet.
    pub inflight: BTreeMap<usize, HashSet<String>>,
    /// The keys and databases commands running now touch.
    pub pins: Pins,
    /// Whether everything on disk is to be deleted (`FLUSHALL`), and how far
    /// that has got.
    pub disk_flush: DiskFlush,
}

/// Where a `FLUSHALL` of a state kept on disk has got: its memory is cleared
/// at once, its disk on the next write (see [`Inner::flush_all`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DiskFlush {
    /// None to do.
    #[default]
    None,
    /// To be done by the next write.
    Queued,
    /// Being done by the write under way.
    Writing,
}

impl Default for Inner {
    fn default() -> Self {
        Self::new()
    }
}

impl Inner {
    pub fn new() -> Self {
        Inner {
            dbs: BTreeMap::new(),
            scripts: HashMap::new(),
            passwords: HashMap::new(),
            now: None,
            skew: Duration::ZERO,
            rng: StdRng::from_os_rng(),
            memory: None,
            unpersisted: None,
            mounted: BTreeMap::new(),
            backing: None,
            partial: HashSet::new(),
            persistent: HashSet::new(),
            inflight: BTreeMap::new(),
            pins: Pins::default(),
            disk_flush: DiskFlush::None,
        }
    }

    /// A copy of the data, for a namespace forked from this one: the
    /// databases, the cached scripts and the mock time. Its passwords are its
    /// own to set, and it has no memory limit and is not kept on disk. Only
    /// what is in memory is copied: read in what is on disk first.
    pub fn fork(&self) -> Self {
        Inner {
            dbs: self.dbs.clone(),
            scripts: self.scripts.clone(),
            passwords: HashMap::new(),
            now: self.now,
            skew: self.skew,
            rng: StdRng::from_os_rng(),
            memory: None,
            unpersisted: None,
            mounted: self.mounted.clone(),
            backing: None,
            partial: HashSet::new(),
            persistent: self.persistent.clone(),
            inflight: BTreeMap::new(),
            pins: Pins::default(),
            disk_flush: DiskFlush::None,
        }
    }

    /// The number of the database mounted as `name`, if one is.
    pub fn mounted_number(&self, name: &str) -> Option<usize> {
        self.mounted
            .iter()
            .find_map(|(&idx, mounted)| (mounted == name).then_some(idx))
    }

    /// Mounts the database `name` and returns its number: the lowest no
    /// other database has, mounted or holding keys. A database mounted already
    /// keeps its number. Nothing is read from disk: a key is read when a
    /// command touches it (see [`crate::lazy`]).
    ///
    /// A `persistent` database's keys are never evicted; on a server kept on
    /// disk, one that is written there may be dropped from memory instead.
    /// Mounting again can make a database persistent, never the reverse.
    pub fn mount(&mut self, name: &str, persistent: bool) -> usize {
        let idx = match self.mounted_number(name) {
            Some(idx) => idx,
            None => {
                let idx = (0..)
                    .find(|idx| {
                        !self.mounted.contains_key(idx)
                            && self.dbs.get(idx).is_none_or(|db| db.keys.is_empty())
                    })
                    .expect("a free database number");
                self.mounted.insert(idx, name.to_owned());
                // After a FLUSHALL not yet written, what the disk has of it
                // is gone already.
                if self.backing.is_some() && self.disk_flush == DiskFlush::None {
                    self.partial.insert(idx);
                }
                idx
            }
        };
        if persistent && self.persistent.insert(idx) && self.backing.is_none() {
            // Nowhere to drop its keys to: they stay in memory.
            if let Some(memory) = &mut self.memory {
                memory.protect(idx);
            }
        }
        idx
    }

    /// Whether `key` of database `idx` was changed — deleted included — and
    /// not yet written to disk: memory, not the disk, has it as it is.
    fn unwritten(&self, idx: usize, key: &str) -> bool {
        let has = |sets: &BTreeMap<usize, HashSet<String>>| {
            sets.get(&idx).is_some_and(|keys| keys.contains(key))
        };
        self.unpersisted.as_ref().is_some_and(has) || has(&self.inflight)
    }

    /// Reads in from disk what `touches` touches and memory does not have
    /// (see [`crate::lazy`]).
    pub fn fault_in(&mut self, touches: &Touches) -> Result<(), String> {
        let Some(backing) = self.backing.clone() else {
            return Ok(());
        };
        if self.disk_flush != DiskFlush::None {
            return Ok(());
        }
        let now = self.effective_now();

        let mut whole: Vec<usize> = touches.dbs.clone();
        if touches.every_db {
            whole.extend(self.partial.iter().copied());
        }
        for idx in whole {
            if !self.partial.contains(&idx) {
                continue;
            }
            let Some(name) = self.mounted.get(&idx).cloned() else {
                continue;
            };
            let mut skip = self
                .unpersisted
                .as_ref()
                .and_then(|u| u.get(&idx))
                .cloned()
                .unwrap_or_default();
            skip.extend(self.inflight.get(&idx).into_iter().flatten().cloned());
            let db = self.dbs.entry(idx).or_default();
            let loaded = backing.load_all(&name, db, &skip, now)?;
            for key in &loaded.stored {
                self.adopt(idx, key);
            }
            self.expired_on_disk(idx, loaded.expired);
            self.partial.remove(&idx);
        }

        for (idx, key) in &touches.keys {
            let idx = *idx;
            if !self.partial.contains(&idx)
                || self.db(idx).keys.contains_key(key)
                || self.unwritten(idx, key)
            {
                continue;
            }
            let Some(name) = self.mounted.get(&idx).cloned() else {
                continue;
            };
            let db = self.dbs.entry(idx).or_default();
            match backing.load(&name, key, db, now)? {
                Loaded::Stored => self.adopt(idx, key),
                Loaded::Expired => self.expired_on_disk(idx, vec![key.clone()]),
                Loaded::Missing => {}
            }
        }
        Ok(())
    }

    /// Takes `key` of database `idx`, just read in, as it is: no change to
    /// write, but data to count.
    fn adopt(&mut self, idx: usize, key: &str) {
        let Some(db) = self.dbs.get_mut(&idx) else {
            return;
        };
        db.forget_changes(key);
        if let Some(memory) = &mut self.memory {
            memory.record(idx, key, estimate_size(db, key));
        }
    }

    /// Queues `keys` of database `idx`, found expired on disk, to be deleted
    /// from it.
    fn expired_on_disk(&mut self, idx: usize, keys: Vec<String>) {
        if let Some(unpersisted) = &mut self.unpersisted
            && !keys.is_empty()
        {
            unpersisted.entry(idx).or_default().extend(keys);
        }
    }

    /// Accounts for the keys changed since the last call: re-estimates what
    /// they take up, evicting keys if that is over the memory limit, and
    /// queues them to be written to disk. Runs whenever the state is unlocked
    /// (see [`StateGuard`]), so that every change is seen whatever made it.
    pub fn settle(&mut self) {
        // Evicting deletes keys, which are changes of their own: go round
        // again for them.
        while self.take_changes() && self.evict() {}
    }

    /// Starts limiting what the data takes up to `limit`, counting what is
    /// there already — and evicting from it, if that is over.
    pub fn limit_memory(&mut self, mut limit: MemoryLimit) {
        for (&idx, db) in &self.dbs {
            for key in db.keys.keys() {
                limit.record(idx, key, estimate_size(db, key));
            }
        }
        self.memory = Some(limit);
        self.evict();
        self.settle();
    }

    /// Accounts for the keys changed since the last call. `false` if none
    /// had.
    fn take_changes(&mut self) -> bool {
        let mut changed_any = false;
        for (&idx, db) in self.dbs.iter_mut() {
            if !db.has_changes() {
                continue;
            }
            changed_any = true;
            let changed = db.take_changed();
            if let Some(memory) = &mut self.memory {
                for key in &changed {
                    memory.record(idx, key, estimate_size(db, key));
                }
            }
            if let Some(unpersisted) = &mut self.unpersisted {
                unpersisted.entry(idx).or_default().extend(changed);
            }
        }
        changed_any
    }

    /// Evicts keys until the data is within the memory limit, or there are
    /// none left that may be. `false` if none were.
    ///
    /// The keys written least recently go first, but for those a running
    /// command touches (see [`crate::lazy`]). A key of a persistent database
    /// is only dropped from memory, and only once it is on disk; any other is
    /// deleted, as a cache's would be.
    pub fn evict(&mut self) -> bool {
        let Some(memory) = &mut self.memory else {
            return false;
        };
        let mut evicted = false;
        let mut after = None;
        while memory.over() {
            let Some((age, (idx, key))) = memory.oldest_after(after) else {
                break;
            };
            after = Some(age);
            if self.pins.holds(idx, &key) {
                continue;
            }
            let Some(db) = self.dbs.get_mut(&idx) else {
                memory.record(idx, &key, None);
                continue;
            };
            if self.persistent.contains(&idx) {
                let has = |sets: &BTreeMap<usize, HashSet<String>>| {
                    sets.get(&idx).is_some_and(|keys| keys.contains(&key))
                };
                let unwritten = self.unpersisted.as_ref().is_some_and(has) || has(&self.inflight);
                if self.backing.is_none() || unwritten {
                    continue;
                }
                db.unload(&key);
                self.partial.insert(idx);
            } else {
                db.del(&key);
            }
            memory.record(idx, &key, None);
            evicted = true;
        }
        evicted
    }

    /// Empties every database (`FLUSHALL`). For a state kept on disk that is
    /// every database stored there too, mounted or not: none of it is read
    /// again, and the next write deletes it all.
    pub fn flush_all(&mut self) {
        for db in self.dbs.values_mut() {
            db.flush();
        }
        if self.backing.is_some() {
            self.partial.clear();
            self.disk_flush = DiskFlush::Queued;
        }
    }

    /// Swaps databases `a` and `b` (`SWAPDB`), each of their keys changing
    /// from one to the other.
    pub fn swap_dbs(&mut self, a: usize, b: usize) {
        let first = self.dbs.remove(&a).unwrap_or_default();
        let second = self.dbs.remove(&b).unwrap_or_default();
        let mut moved: Vec<String> = first.keys.keys().cloned().collect();
        moved.extend(second.keys.keys().cloned());
        self.dbs.insert(a, second);
        self.dbs.insert(b, first);
        for idx in [a, b] {
            self.db_mut(idx).mark_changed(&moved);
        }
    }

    /// The time: when the running script or transaction started (see
    /// [`freeze_clock`]), or the mock time if there is one, or real time plus
    /// what has been fast-forwarded.
    pub fn effective_now(&self) -> SystemTime {
        FROZEN
            .get()
            .or(self.now)
            .unwrap_or_else(|| SystemTime::now() + self.skew)
    }

    /// Moves the clock forward by `duration`, expiring what is due by then.
    pub fn fast_forward(&mut self, duration: Duration) {
        match &mut self.now {
            Some(now) => *now += duration,
            None => self.skew += duration,
        }
        self.expire_due();
    }

    /// [`Self::effective_now`] in Unix milliseconds, as Redis keeps time.
    pub fn now_ms(&self) -> i64 {
        unix_ms(self.effective_now())
    }

    /// Deletes the keys and hash fields whose deadline has passed.
    pub fn expire_due(&mut self) {
        let now = self.now_ms();
        for db in self.dbs.values_mut() {
            db.expire_due(now);
        }
    }

    /// Get a reference to a database.
    pub fn db(&self, idx: usize) -> &RedisDB {
        static EMPTY: LazyLock<RedisDB> = LazyLock::new(RedisDB::new);
        self.dbs.get(&idx).unwrap_or(&EMPTY)
    }

    /// Get a mutable reference to a database.
    pub fn db_mut(&mut self, idx: usize) -> &mut RedisDB {
        self.dbs.entry(idx).or_default()
    }
}

/// A server's namespaces, by name.
type Namespaces = Mutex<HashMap<String, Arc<SharedState>>>;

/// How a state reaches its server's namespaces. The table holds its
/// namespaces, so only the server's own state holds the table.
enum NamespaceTable {
    Server(Arc<Namespaces>),
    Namespace(Weak<Namespaces>),
}

/// The shared state wrapper used across the connections of one namespace.
/// `inner` is a std::sync::Mutex (not tokio::sync::Mutex) because we never
/// hold the lock across an .await point.
///
/// A server has the state it starts with and any number of namespaces: states
/// of their own, behind the same listener, that share nothing with it or with
/// each other — not keys, nor channels, nor blocked clients. A connection
/// starts in the server's own state and moves to a namespace by authenticating
/// as the user of that name (see `AUTH`).
pub struct SharedState {
    /// The inner database state.
    pub inner: std::sync::Mutex<Inner>,
    /// Notifies blocking commands (BLPOP, XREAD BLOCK, etc.) when data changes.
    pub notify: Notify,
    /// Shutdown signal broadcaster.
    pub shutdown_tx: broadcast::Sender<()>,
    /// Total connections received (cumulative).
    pub total_connections_received: AtomicU64,
    /// Currently connected clients.
    pub connected_clients: AtomicU64,
    /// Total commands processed (cumulative).
    pub total_commands_processed: AtomicU64,
    /// Pub/Sub subscriber registry.
    pub pubsub: std::sync::Mutex<crate::pubsub::PubsubRegistry>,
    /// Command dispatch table (set once at server startup, used by Lua
    /// scripting). One for the server, shared by its namespaces.
    pub command_table: Arc<OnceLock<Arc<crate::dispatch::CommandTable>>>,
    /// The server's namespaces.
    namespaces: NamespaceTable,
    /// Whether keys may be on disk only, to read in before a command runs
    /// (see [`crate::lazy`]).
    lazy: AtomicBool,
    /// What admits client commands, shared by a server's state and its
    /// namespaces': closing one closes them all (see [`Gate`]).
    gate: Arc<Gate>,
}

/// What admits client commands to a server and its namespaces, and lets
/// closing the server wait for those running when it is called and finish
/// before any later one starts.
#[derive(Debug, Default)]
struct Gate {
    /// Held to read by each client command for as long as it runs, and to
    /// write by closing.
    running: tokio::sync::RwLock<()>,
    /// Whether the server is closed: no client command runs.
    closed: AtomicBool,
    /// How many times the server has been closed. A command that waited
    /// through a close is turned away, even if the server has been reopened
    /// by the time it would run: it came before the close.
    closes: AtomicU64,
}

impl SharedState {
    pub fn new() -> Arc<Self> {
        Self::with_inner(Inner::new())
    }

    /// A server's state, starting from `inner`.
    pub fn with_inner(inner: Inner) -> Arc<Self> {
        let (shutdown_tx, _) = broadcast::channel(1);
        Arc::new(SharedState {
            inner: std::sync::Mutex::new(inner),
            notify: Notify::new(),
            shutdown_tx,
            total_connections_received: AtomicU64::new(0),
            connected_clients: AtomicU64::new(0),
            total_commands_processed: AtomicU64::new(0),
            pubsub: std::sync::Mutex::new(crate::pubsub::PubsubRegistry::new()),
            command_table: Arc::new(OnceLock::new()),
            namespaces: NamespaceTable::Server(Arc::default()),
            lazy: AtomicBool::new(false),
            gate: Arc::default(),
        })
    }

    /// The server's namespaces, unless the server is gone.
    fn namespaces(&self) -> Option<Arc<Namespaces>> {
        match &self.namespaces {
            NamespaceTable::Server(table) => Some(Arc::clone(table)),
            NamespaceTable::Namespace(table) => table.upgrade(),
        }
    }

    /// A state holding `inner` for a namespace of this state's server. It
    /// stops when the server does.
    fn member(&self, table: &Arc<Namespaces>, inner: Inner) -> Arc<Self> {
        Arc::new(SharedState {
            inner: std::sync::Mutex::new(inner),
            notify: Notify::new(),
            shutdown_tx: self.shutdown_tx.clone(),
            total_connections_received: AtomicU64::new(0),
            connected_clients: AtomicU64::new(0),
            total_commands_processed: AtomicU64::new(0),
            pubsub: std::sync::Mutex::new(crate::pubsub::PubsubRegistry::new()),
            command_table: Arc::clone(&self.command_table),
            namespaces: NamespaceTable::Namespace(Arc::downgrade(table)),
            lazy: AtomicBool::new(false),
            gate: Arc::clone(&self.gate),
        })
    }

    /// The namespace called `name`, if the server has one.
    pub fn namespace(&self, name: &str) -> Option<Arc<Self>> {
        self.namespaces()?.lock().unwrap().get(name).cloned()
    }

    /// The server's namespaces.
    pub fn all_namespaces(&self) -> Vec<Arc<Self>> {
        match self.namespaces() {
            Some(table) => table.lock().unwrap().values().cloned().collect(),
            None => Vec::new(),
        }
    }

    /// The namespace called `name`, created empty if the server has none.
    pub fn namespace_or_create(&self, name: &str) -> Arc<Self> {
        let Some(table) = self.namespaces() else {
            return self.member(&Arc::default(), Inner::new());
        };
        let mut namespaces = table.lock().unwrap();
        if let Some(found) = namespaces.get(name) {
            return Arc::clone(found);
        }
        let created = self.member(&table, Inner::new());
        namespaces.insert(name.to_string(), Arc::clone(&created));
        created
    }

    /// Makes the namespace `name` a copy of this state as it is now: its
    /// databases, cached scripts and mock time, with no subscribers and no
    /// blocked clients. What the copy and the original store from here on,
    /// neither sees of the other. A namespace already called `name` is
    /// replaced; the connections in it keep the one they have.
    pub fn fork(&self, name: &str) -> Arc<Self> {
        let inner = {
            let mut state = self.lock();
            // What is on disk only is the original's as much as what is in
            // memory. Read it all in; a copy with any missing is no copy.
            let every_db = Touches {
                every_db: true,
                ..Default::default()
            };
            if let Err(e) = state.fault_in(&every_db) {
                panic!("forking a state whose data cannot be read from disk: {e}");
            }
            state.fork()
        };
        let table = self.namespaces().unwrap_or_default();
        let forked = self.member(&table, inner);
        table
            .lock()
            .unwrap()
            .insert(name.to_string(), Arc::clone(&forked));
        forked
    }

    /// Removes the namespace `name`, which is freed once the connections in
    /// it close. `false` if the server has none of that name.
    pub fn drop_namespace(&self, name: &str) -> bool {
        self.namespaces()
            .is_some_and(|table| table.lock().unwrap().remove(name).is_some())
    }

    /// Reads keys of mounted databases from `backing` as commands touch them,
    /// rather than holding the databases in memory whole (see
    /// [`crate::lazy`]).
    pub fn set_backing(&self, backing: Arc<dyn Backing>) {
        self.lock().backing = Some(backing);
        self.lazy.store(true, Ordering::Release);
    }

    /// Starts a client command, waiting while the server is being closed:
    /// what is returned is held until the command is done, `None` if the
    /// server is closed — or was closed while the command waited — and it is
    /// not to run.
    pub async fn begin_command(&self) -> Option<tokio::sync::RwLockReadGuard<'_, ()>> {
        let closes = self.gate.closes.load(Ordering::Acquire);
        let running = self.gate.running.read().await;
        let admitted = !self.gate.closed.load(Ordering::Acquire)
            && self.gate.closes.load(Ordering::Acquire) == closes;
        admitted.then_some(running)
    }

    /// Closes the server — its own state and its namespaces' — to client
    /// commands, once those running now are done, and runs `then` before any
    /// later one could start. A closed server can be [reopened](Self::reopen).
    pub async fn close<T>(&self, then: impl AsyncFnOnce() -> T) -> T {
        let _quiet = self.gate.running.write().await;
        self.gate.closed.store(true, Ordering::Release);
        let done = then().await;
        // Last, so that the commands waiting meanwhile see it.
        self.gate.closes.fetch_add(1, Ordering::AcqRel);
        done
    }

    /// Opens a [closed](Self::close) server to client commands again: those
    /// that come from now on, not those that waited through the close.
    pub fn reopen(&self) {
        self.gate.closed.store(false, Ordering::Release);
    }

    /// Whether keys may be on disk only (see [`Self::set_backing`]).
    pub fn is_lazy(&self) -> bool {
        self.lazy.load(Ordering::Acquire)
    }

    /// Lock the inner state. What has expired is deleted first, so that no
    /// one sees it.
    pub fn lock(&self) -> StateGuard<'_> {
        let mut guard = StateGuard(self.inner.lock().unwrap());
        guard.expire_due();
        guard
    }
}

/// The locked inner state of a [`SharedState`], which settles what was changed
/// while it was held (see [`Inner::settle`]) on being released.
pub struct StateGuard<'a>(MutexGuard<'a, Inner>);

impl Deref for StateGuard<'_> {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl DerefMut for StateGuard<'_> {
    fn deref_mut(&mut self) -> &mut Inner {
        &mut self.0
    }
}

impl Drop for StateGuard<'_> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.0.settle();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redis_db_string_set_get() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();

        db.string_set("hello", b"world".to_vec(), now);
        assert_eq!(db.string_get("hello"), Some(&b"world".to_vec()));
        assert_eq!(db.key_type("hello"), Some(KeyType::String));
    }

    #[test]
    fn test_redis_db_del() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();

        db.string_set("key", b"val".to_vec(), now);
        assert!(db.exists("key", now));
        assert!(db.del("key"));
        assert!(!db.exists("key", now));
        assert_eq!(db.string_get("key"), None);
    }

    #[test]
    fn test_redis_db_del_nonexistent() {
        let mut db = RedisDB::new();
        assert!(!db.del("nope"));
    }

    #[test]
    fn test_redis_db_type_check() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();

        db.string_set("str", b"val".to_vec(), now);
        assert_eq!(db.key_type("str"), Some(KeyType::String));
        assert_eq!(db.key_type("nonexistent"), None);
    }

    #[test]
    fn test_redis_db_ttl_expiration() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();

        db.string_set("ephemeral", b"data".to_vec(), now);
        db.set_expiry("ephemeral", 10_000);

        db.expire_due(9_999);
        assert!(db.keys.contains_key("ephemeral"));

        db.expire_due(10_000);
        assert!(!db.keys.contains_key("ephemeral"));
        assert_eq!(db.string_get("ephemeral"), None);
    }

    #[test]
    fn keys_expire_in_turn_whatever_order_their_deadlines_were_set() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();
        for key in ["late", "early", "middle"] {
            db.string_set(key, b"v".to_vec(), now);
        }
        db.set_expiry("late", 30);
        db.set_expiry("early", 10);
        db.set_expiry("middle", 20);

        db.expire_due(10);
        assert_eq!(db.all_keys(), ["late", "middle"]);
        db.expire_due(20);
        assert_eq!(db.all_keys(), ["late"]);
        // A deadline set after a sweep, earlier than any left.
        db.string_set("sooner", b"v".to_vec(), now);
        db.set_expiry("sooner", 25);
        db.expire_due(25);
        assert_eq!(db.all_keys(), ["late"]);
        db.expire_due(30);
        assert!(db.keys.is_empty());
    }

    #[test]
    fn hash_fields_expire_and_take_the_emptied_hash_with_them() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();
        db.hash_set(
            "h",
            &[("a".into(), b"1".to_vec()), ("b".into(), b"2".to_vec())],
            now,
        );
        db.set_field_expiry("h", "a", 10);
        db.set_field_expiry("h", "b", 20);

        db.expire_due(10);
        assert_eq!(db.hash_fields("h"), ["b"]);
        assert_eq!(db.field_expiry("h", "a"), None);
        db.expire_due(20);
        assert!(!db.keys.contains_key("h"));
    }

    /// What `deadlines` should hold, from `expires` and `field_expires`.
    fn deadlines_in_maps(db: &RedisDB) -> BTreeSet<(i64, String, Option<String>)> {
        let keys = db
            .expires
            .iter()
            .map(|(key, &when)| (when, key.clone(), None));
        let fields = db.field_expires.iter().flat_map(|(key, fields)| {
            fields
                .iter()
                .map(|(field, &when)| (when, key.clone(), Some(field.clone())))
        });
        keys.chain(fields).collect()
    }

    #[test]
    fn the_deadline_index_keeps_up_with_every_change() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();
        let pairs = |fields: &[&str]| -> Vec<(String, Vec<u8>)> {
            fields
                .iter()
                .map(|f| (f.to_string(), b"v".to_vec()))
                .collect()
        };
        let check = |db: &RedisDB, step: &str| {
            assert_eq!(db.deadlines, deadlines_in_maps(db), "after {step}");
        };

        db.string_set("a", b"1".to_vec(), now);
        db.set_expiry("a", 50);
        db.set_expiry("a", 40);
        check(&db, "set_expiry twice");
        db.string_set("b", b"1".to_vec(), now);
        db.set_expiry("b", 30);
        db.persist("b");
        check(&db, "persist");

        db.hash_set("h", &pairs(&["x", "y", "z"]), now);
        db.set_field_expiry("h", "x", 20);
        db.set_field_expiry("h", "x", 25);
        db.set_field_expiry("h", "y", 35);
        db.set_field_expiry("h", "z", 60);
        check(&db, "set_field_expiry");
        db.hash_set("h", &pairs(&["y"]), now);
        check(&db, "hash_set");
        db.hash_del("h", &["z".into()], now);
        check(&db, "hash_del");

        db.copy_key("h", "h2", now);
        check(&db, "copy_key");
        db.rename("h", "h3", now);
        check(&db, "rename");
        db.rename("a", "h2", now);
        check(&db, "rename onto a key with deadlines");
        db.set_field_expiries("h3", HashMap::from([("x".into(), 70)]));
        check(&db, "set_field_expiries");
        db.unload("h3");
        check(&db, "unload");

        db.expire_due(39);
        check(&db, "expire_due(39)");
        db.expire_due(40);
        check(&db, "expire_due(40)");
        db.del("b");
        check(&db, "del");
        db.flush();
        check(&db, "flush");
    }

    #[test]
    fn deleting_a_hash_field_drops_its_deadline() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();
        db.hash_set(
            "h",
            &[("a".into(), b"1".to_vec()), ("b".into(), b"2".to_vec())],
            now,
        );
        db.set_field_expiry("h", "a", 10);
        db.hash_del("h", &["a".into()], now);
        db.hash_set("h", &[("a".into(), b"new".to_vec())], now);

        db.expire_due(10);
        assert_eq!(db.hash_fields("h"), ["a", "b"]);
    }

    #[test]
    fn test_redis_db_flush() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();

        db.string_set("a", b"1".to_vec(), now);
        db.string_set("b", b"2".to_vec(), now);
        assert_eq!(db.keys.len(), 2);

        db.flush();
        assert!(db.keys.is_empty());
        assert!(db.string_keys.is_empty());
    }

    #[test]
    fn test_redis_db_all_keys_sorted() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();

        db.string_set("charlie", b"3".to_vec(), now);
        db.string_set("alpha", b"1".to_vec(), now);
        db.string_set("bravo", b"2".to_vec(), now);

        assert_eq!(db.all_keys(), vec!["alpha", "bravo", "charlie"]);
    }

    #[test]
    fn test_redis_db_key_version() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();

        db.string_set("k", b"v1".to_vec(), now);
        let v1 = db.key_version["k"];

        db.string_set("k", b"v2".to_vec(), now);
        let v2 = db.key_version["k"];

        assert!(v2 > v1);
    }

    #[test]
    fn test_redis_db_overwrite_type() {
        let mut db = RedisDB::new();
        let now = SystemTime::now();

        db.string_set("key", b"val".to_vec(), now);
        assert_eq!(db.key_type("key"), Some(KeyType::String));

        db.string_set("key", b"new_val".to_vec(), now);
        assert_eq!(db.string_get("key"), Some(&b"new_val".to_vec()));
    }

    #[test]
    fn test_inner_dbs_exist_once_written_to() {
        let mut inner = Inner::new();
        assert!(inner.db(4096).keys.is_empty());
        assert!(inner.dbs.is_empty());

        let now = inner.effective_now();
        inner.db_mut(4096).string_set("key", b"value".to_vec(), now);
        assert_eq!(inner.db(4096).string_get("key"), Some(&b"value".to_vec()));
        assert!(inner.db(0).keys.is_empty());
    }

    #[test]
    fn test_inner_effective_now_real() {
        let inner = Inner::new();
        let now = inner.effective_now();
        let real_now = SystemTime::now();
        let diff = real_now.duration_since(now).unwrap_or(Duration::ZERO);
        assert!(diff < Duration::from_secs(1));
    }

    #[test]
    fn test_inner_effective_now_mock() {
        let mut inner = Inner::new();
        let mock_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        inner.now = Some(mock_time);
        assert_eq!(inner.effective_now(), mock_time);
    }

    /// A command that waited while the server closed is turned away, even
    /// though the server is open again by the time it would run.
    #[tokio::test]
    async fn a_command_waiting_through_a_close_never_runs() {
        let state = SharedState::new();
        // Closed and reopened straight after, before anything waiting could
        // look (on this one thread, nothing else runs in between).
        let closing = {
            let state = Arc::clone(&state);
            tokio::spawn(async move {
                state
                    .close(async || tokio::time::sleep(Duration::from_millis(50)).await)
                    .await;
                state.reopen();
            })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        let waiting = {
            let state = Arc::clone(&state);
            tokio::spawn(async move { state.begin_command().await.is_some() })
        };
        closing.await.unwrap();
        assert!(
            !waiting.await.unwrap(),
            "a command from before the close ran"
        );
        assert!(
            state.begin_command().await.is_some(),
            "one after it did not"
        );
    }

    /// Closing a server closes its namespaces with it.
    #[tokio::test]
    async fn closing_a_server_closes_its_namespaces() {
        let state = SharedState::new();
        let namespace = state.namespace_or_create("test");
        state.close(async || ()).await;
        assert!(namespace.begin_command().await.is_none());
        state.reopen();
        assert!(namespace.begin_command().await.is_some());
    }

    #[test]
    fn test_shared_state_lock() {
        let state = SharedState::new();
        {
            let mut inner = state.lock();
            inner
                .db_mut(0)
                .string_set("test", b"value".to_vec(), SystemTime::now());
        }
        {
            let inner = state.lock();
            assert_eq!(inner.db(0).string_get("test"), Some(&b"value".to_vec()));
        }
    }
}
