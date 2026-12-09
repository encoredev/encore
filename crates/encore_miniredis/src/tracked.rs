//! A key-indexed map that records which of its keys were changed.
//!
//! Every value a database holds lives in one of these, so a key written by any
//! command — or any other path into a [`RedisDB`](crate::db::RedisDB) — is known
//! to have changed without each command having to say so. That is what memory
//! accounting and write-behind persistence are fed from (see
//! [`Inner::settle`](crate::db::Inner::settle)).
//!
//! The map can be read freely; the only ways to change it are the methods
//! here, each of which records the key.
//!
//! # Shared values
//!
//! A map of [`Shared`] values holds each behind an `Arc`, so that a snapshot
//! of one ([`Tracked::share`]) costs a reference count, whatever its size: a
//! key can be encoded for disk from its snapshot after the state is unlocked.
//! Changing a value whose snapshot is still held copies it first
//! (`Arc::make_mut`), leaving the snapshot as it was.

use std::borrow::Borrow;
use std::collections::HashSet;
use std::collections::hash_map::{self, HashMap};
use std::ops::Index;
use std::sync::Arc;

/// How a map holds its values: in place, or [shared](Shared).
pub trait Slot {
    type Value;

    fn new(value: Self::Value) -> Self;
    fn get(&self) -> &Self::Value;
    fn get_mut(&mut self) -> &mut Self::Value;
    /// The value, or a copy of it if a snapshot still shares it.
    fn into_value(self) -> Self::Value;
}

/// A value held in place.
#[derive(Clone, Debug, Default)]
pub struct Inline<V>(V);

impl<V> Slot for Inline<V> {
    type Value = V;

    fn new(value: V) -> Self {
        Inline(value)
    }

    fn get(&self) -> &V {
        &self.0
    }

    fn get_mut(&mut self) -> &mut V {
        &mut self.0
    }

    fn into_value(self) -> V {
        self.0
    }
}

/// A value held behind an `Arc`, which snapshots of it share (see the
/// [module docs](self)). So do copies of the map — a namespace forked from a
/// state — until one of them changes it.
#[derive(Clone, Debug, Default)]
pub struct Shared<V>(Arc<V>);

impl<V: Clone> Slot for Shared<V> {
    type Value = V;

    fn new(value: V) -> Self {
        Shared(Arc::new(value))
    }

    fn get(&self) -> &V {
        &self.0
    }

    fn get_mut(&mut self) -> &mut V {
        Arc::make_mut(&mut self.0)
    }

    fn into_value(self) -> V {
        Arc::unwrap_or_clone(self.0)
    }
}

/// A map of values held in place.
pub type Tracked<V> = TrackedMap<Inline<V>>;
/// A map of [shared](Shared) values.
pub type TrackedShared<V> = TrackedMap<Shared<V>>;

#[derive(Clone, Debug)]
pub struct TrackedMap<S> {
    map: HashMap<String, S>,
    changed: HashSet<String>,
}

impl<S> Default for TrackedMap<S> {
    fn default() -> Self {
        TrackedMap {
            map: HashMap::new(),
            changed: HashSet::new(),
        }
    }
}

impl<S: Slot> TrackedMap<S> {
    pub fn get<Q>(&self, key: &Q) -> Option<&S::Value>
    where
        String: Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.map.get(key).map(Slot::get)
    }

    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        String: Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.map.contains_key(key)
    }

    pub fn keys(&self) -> hash_map::Keys<'_, String, S> {
        self.map.keys()
    }

    pub fn values(&self) -> impl Iterator<Item = &S::Value> {
        self.map.values().map(Slot::get)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &S::Value)> {
        self.map.iter().map(|(key, slot)| (key, slot.get()))
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn insert(&mut self, key: String, value: S::Value) -> Option<S::Value> {
        self.changed.insert(key.clone());
        self.map.insert(key, S::new(value)).map(Slot::into_value)
    }

    pub fn remove(&mut self, key: &str) -> Option<S::Value> {
        let removed = self.map.remove(key);
        if removed.is_some() {
            self.changed.insert(key.to_owned());
        }
        removed.map(Slot::into_value)
    }

    /// The value of `key`, to change. The key is recorded as changed whether
    /// or not the caller goes on to change it.
    pub fn get_mut(&mut self, key: &str) -> Option<&mut S::Value> {
        let value = self.map.get_mut(key)?;
        self.changed.insert(key.to_owned());
        Some(value.get_mut())
    }

    /// The entry for `key`, which is recorded as changed.
    pub fn entry(&mut self, key: String) -> Entry<'_, S> {
        self.changed.insert(key.clone());
        Entry(self.map.entry(key))
    }

    pub fn clear(&mut self) {
        self.changed.extend(self.map.drain().map(|(key, _)| key));
    }

    /// Removes `key` without recording it as changed: for a value dropped
    /// from memory that is still where it is kept (see [`crate::lazy`]).
    pub fn remove_untracked(&mut self, key: &str) {
        self.map.remove(key);
    }

    /// Forgets that `key` changed: for a value read in from where it is kept,
    /// which is no change to it.
    pub fn unmark(&mut self, key: &str) {
        self.changed.remove(key);
    }

    /// Records `key` as changed without changing it.
    pub fn mark(&mut self, key: &str) {
        self.changed.insert(key.to_owned());
    }

    /// Moves the keys changed since the last call into `into`.
    pub fn drain_changed(&mut self, into: &mut HashSet<String>) {
        if into.is_empty() {
            std::mem::swap(into, &mut self.changed);
        } else {
            into.extend(self.changed.drain());
        }
    }

    pub fn has_changes(&self) -> bool {
        !self.changed.is_empty()
    }
}

impl<V> TrackedShared<V> {
    /// A snapshot of the value of `key`: what it is now, whatever it is
    /// changed to later.
    pub fn share(&self, key: &str) -> Option<Arc<V>> {
        self.map.get(key).map(|shared| Arc::clone(&shared.0))
    }
}

impl<S: Slot> Index<&str> for TrackedMap<S> {
    type Output = S::Value;

    fn index(&self, key: &str) -> &S::Value {
        self.get(key).expect("no entry for key")
    }
}

/// An entry of a [`TrackedMap`], already recorded as changed.
pub struct Entry<'a, S>(hash_map::Entry<'a, String, S>);

impl<'a, S: Slot> Entry<'a, S> {
    pub fn or_insert(self, value: S::Value) -> &'a mut S::Value {
        self.0.or_insert_with(|| S::new(value)).get_mut()
    }

    pub fn or_default(self) -> &'a mut S::Value
    where
        S::Value: Default,
    {
        self.0
            .or_insert_with(|| S::new(Default::default()))
            .get_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed<S: Slot>(map: &mut TrackedMap<S>) -> Vec<String> {
        let mut out = HashSet::new();
        map.drain_changed(&mut out);
        let mut out: Vec<String> = out.into_iter().collect();
        out.sort();
        out
    }

    #[test]
    fn every_way_of_changing_a_key_records_it() {
        let mut map = Tracked::default();
        map.insert("a".to_owned(), 1);
        *map.entry("b".to_owned()).or_insert(0) += 1;
        assert_eq!(changed(&mut map), ["a", "b"]);

        *map.get_mut("a").unwrap() += 1;
        map.remove("b");
        assert_eq!(changed(&mut map), ["a", "b"]);

        map.clear();
        assert_eq!(changed(&mut map), ["a"]);
    }

    #[test]
    fn reads_and_misses_record_nothing() {
        let mut map = Tracked::default();
        map.insert("a".to_owned(), 1);
        changed(&mut map);

        assert_eq!(map.get("a"), Some(&1));
        assert!(map.get_mut("missing").is_none());
        assert!(map.remove("missing").is_none());
        assert!(changed(&mut map).is_empty());
    }

    #[test]
    fn a_snapshot_keeps_the_value_it_was_taken_of() {
        let mut map = TrackedShared::default();
        map.insert("k".to_owned(), vec![1]);
        let snapshot = map.share("k").unwrap();

        map.get_mut("k").unwrap().push(2);
        map.entry("k".to_owned()).or_default().push(3);
        assert_eq!(*snapshot, [1]);
        assert_eq!(map["k"], [1, 2, 3]);

        // Unshared again, a value is changed in place.
        drop(snapshot);
        let before = map.get("k").unwrap().as_ptr();
        map.get_mut("k").unwrap()[0] = 0;
        assert_eq!(map.get("k").unwrap().as_ptr(), before);
    }

    #[test]
    fn a_copied_map_shares_values_until_one_changes() {
        let mut map = TrackedShared::default();
        map.insert("k".to_owned(), vec![1]);
        let copy = map.clone();
        assert!(Arc::ptr_eq(
            &map.share("k").unwrap(),
            &copy.share("k").unwrap()
        ));

        map.get_mut("k").unwrap().push(2);
        assert_eq!(map["k"], [1, 2]);
        assert_eq!(copy["k"], [1]);
    }
}
