//! One instrument's series, by attribute set.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::SystemTime;

use opentelemetry::trace::{SpanContext, SpanId, TraceId};
use opentelemetry::KeyValue;
use rustc_hash::FxHashMap;

use super::aggregate::{Aggregate, Number};
use super::attributes::{self, DecodeError};
use super::exemplar::{self, Exemplar, Reservoir};
use super::Point;

/// The attribute of the series measurements beyond the cardinality limit
/// go to.
pub(crate) const OVERFLOW_ATTRIBUTE: &str = "otel.metric.overflow";

/// Attribute sets an instrument keeps besides the overflow series.
pub(crate) const CARDINALITY_LIMIT: usize = 2000;

/// A power of two.
const SHARDS: usize = 16;

/// An instrument's aggregation: a series per attribute set, compared
/// regardless of order, up to a cardinality limit beyond which measurements
/// go to one overflow series, attributed `otel.metric.overflow=true`, kept
/// apart from a series of that attribute set.
///
/// Series are sharded by attribute hash. A measurement finds its series
/// under its shard's read lock and updates it in place; only a new
/// attribute set takes the write lock. A collection takes each write lock
/// in turn, so a measurement lands wholly before or after it.
///
/// A measurement with encoded attributes (see [`attributes`]) finds its
/// series by the encoding's bytes, in a second index sharded by their hash,
/// and parses them only for an encoding not seen. Up to twice the limit of
/// encodings are remembered, those of the overflow series until a
/// collection frees room under the limit. Its lock is taken before a series
/// shard's, by measurements and by collections dropping series.
///
/// A series not measured since the previous collection is dropped, unless
/// its aggregate keeps idle series ([`Aggregate::KEEP_IDLE`]): then it is
/// kept idle, outside the limit, while fewer than the limit are, and counts
/// against it again when measured.
///
/// A measurement taken in a sampled span is offered to its series'
/// exemplar reservoir.
#[derive(Debug)]
pub(crate) struct Aggregator<A: Aggregate> {
    config: A::Config,
    limit: usize,
    shards: Box<[RwLock<Shard<A>>]>,
    /// Updated under its read lock, collected under its write lock.
    overflow: RwLock<Option<Arc<Series<A>>>>,
    /// Series by the encodings of their attribute sets.
    encodings: Box<[RwLock<Encodings<A>>]>,
    /// Encodings kept.
    encoded: AtomicUsize,
    /// Encodings kept at most, beyond which an encoding not seen is parsed
    /// at each measurement.
    encoding_limit: usize,
    /// Series counted against the limit: all but the overflow series and
    /// idle ones.
    series: AtomicUsize,
    /// Idle series kept.
    idle: AtomicUsize,
    /// The start of the next collection's points.
    start: Mutex<SystemTime>,
}

/// Series by attribute hash.
type Shard<A> = FxHashMap<u64, Vec<Arc<Series<A>>>>;

/// Series by the hash of an encoding of their attribute set.
type Encodings<A> = FxHashMap<u64, Vec<Encoding<A>>>;

#[derive(Debug)]
struct Encoding<A> {
    bytes: Box<[u8]>,
    series: Arc<Series<A>>,
    /// The attributes encoded, for the overflow series' exemplars; empty
    /// for another series, which has them all.
    attrs: Box<[KeyValue]>,
}

#[derive(Debug)]
struct Series<A> {
    attributes: Box<[KeyValue]>,
    overflow: bool,
    /// Dropped by a collection, so its encodings are.
    dropped: AtomicBool,
    /// Measured since the last collection.
    measured: AtomicBool,
    /// Kept while not measured, outside the limit.
    idle: AtomicBool,
    /// The start of its next point when not the collection's: the time of
    /// its last point, for a series idle since.
    since: Mutex<Option<SystemTime>>,
    aggregate: A,
    exemplars: Reservoir,
}

/// A measurement on its way to its series.
#[derive(Clone, Copy)]
struct Measurement<'a, M> {
    value: M,
    attrs: &'a [KeyValue],
    /// The sampled span it was taken in.
    span: Option<(TraceId, SpanId)>,
}

impl<A: Aggregate> Series<A> {
    fn new(config: &A::Config, attributes: Box<[KeyValue]>, overflow: bool) -> Self {
        Series {
            attributes,
            overflow,
            dropped: AtomicBool::new(false),
            measured: AtomicBool::new(false),
            idle: AtomicBool::new(false),
            since: Mutex::new(None),
            aggregate: A::new(config),
            exemplars: Reservoir::default(),
        }
    }

    fn update(&self, config: &A::Config, m: Measurement<'_, A::Measurement>) {
        self.aggregate.update(config, m.value);
        if !self.measured.load(Ordering::Relaxed) {
            self.measured.store(true, Ordering::Relaxed);
        }
        let Some((trace_id, span_id)) = m.span else {
            return;
        };
        let slots = A::exemplar_slots(config);
        let bucket = A::exemplar_bucket(config, m.value);
        self.exemplars.offer(slots, bucket, || Exemplar {
            filtered_attributes: m
                .attrs
                .iter()
                .filter(|kv| !self.attributes.iter().any(|a| a.key == kv.key))
                .cloned()
                .collect(),
            time: SystemTime::now(),
            value: m.value.value(),
            trace_id,
            span_id,
        });
    }

    fn point(&self, config: &A::Config, start: SystemTime, time: SystemTime) -> Point<A::Value> {
        let since = self.since.lock().unwrap_or_else(|p| p.into_inner()).take();
        let start = self.aggregate.restarted().or(since).unwrap_or(start);
        Point {
            attributes: self.attributes.to_vec(),
            start,
            time,
            value: self.aggregate.collect(config),
            exemplars: self.exemplars.collect(),
        }
    }
}

impl<A: Aggregate> Aggregator<A> {
    pub fn new(config: A::Config) -> Self {
        Self::with_limit(config, CARDINALITY_LIMIT)
    }

    /// An aggregator keeping `limit` attribute sets besides the overflow
    /// series.
    pub fn with_limit(config: A::Config, limit: usize) -> Self {
        Aggregator {
            config,
            limit,
            shards: (0..SHARDS).map(|_| RwLock::default()).collect(),
            overflow: RwLock::default(),
            encodings: (0..SHARDS).map(|_| RwLock::default()).collect(),
            encoded: AtomicUsize::new(0),
            encoding_limit: 2 * limit,
            series: AtomicUsize::new(0),
            idle: AtomicUsize::new(0),
            start: Mutex::new(SystemTime::now()),
        }
    }

    pub fn config(&self) -> &A::Config {
        &self.config
    }

    /// Adds `value` to the series of `attrs`, taken in the current
    /// context's span.
    pub fn measure(&self, value: A::Measurement, attrs: &[KeyValue]) {
        self.measure_at(value, attrs, exemplar::sampled_span());
    }

    /// Adds `value` to the series of `attrs`, taken in `span`.
    pub fn measure_in(
        &self,
        value: A::Measurement,
        attrs: &[KeyValue],
        span: Option<&SpanContext>,
    ) {
        self.measure_at(value, attrs, exemplar::sampled(span));
    }

    fn measure_at(
        &self,
        value: A::Measurement,
        attrs: &[KeyValue],
        span: Option<(TraceId, SpanId)>,
    ) {
        if !A::accepts(&self.config, value) {
            return;
        }
        let m = Measurement { value, attrs, span };
        match self.with_series(attrs, |s| self.update(s, m)) {
            Some(true) => {}
            Some(false) => {
                self.overflow(m);
            }
            None => {
                self.insert(m, attributes::canonical(attrs));
            }
        }
    }

    /// Adds `m` to `series`, an idle one counted against the limit again;
    /// `false`, adding nothing, for an idle one beyond the limit.
    fn update(&self, series: &Series<A>, m: Measurement<'_, A::Measurement>) -> bool {
        if A::KEEP_IDLE && series.idle.load(Ordering::Relaxed) && !self.wake(series) {
            return false;
        }
        series.update(&self.config, m);
        true
    }

    /// Counts the idle `series` against the limit; `false`, leaving it
    /// idle, beyond it.
    fn wake(&self, series: &Series<A>) -> bool {
        if !series.idle.swap(false, Ordering::Relaxed) {
            return true;
        }
        if self.reserve() {
            self.idle.fetch_sub(1, Ordering::Relaxed);
            return true;
        }
        series.idle.store(true, Ordering::Relaxed);
        false
    }

    /// Marks the source of the series of `attrs`, if any, restarted now.
    pub fn restart(&self, attrs: &[KeyValue]) {
        self.with_series(attrs, |s| s.aggregate.restart());
    }

    /// `f` of the series of `attrs`, found under its shard's read lock;
    /// `None` without one. Attributes repeating a key are looked up as
    /// their set.
    fn with_series<R>(
        &self,
        attrs: &[KeyValue],
        f: impl FnOnce(&Arc<Series<A>>) -> R,
    ) -> Option<R> {
        let hash = attributes::hash(attrs);
        let shard = self.read(hash);
        if let Some(series) = find(&shard, hash, attrs) {
            return Some(f(series));
        }
        drop(shard);
        if !attributes::repeats_keys(attrs) {
            return None;
        }
        let set = attributes::canonical(attrs);
        let hash = attributes::hash(&set);
        let shard = self.read(hash);
        find(&shard, hash, &set).map(f)
    }

    /// Adds `value` to the series of the encoded attributes `encoded`,
    /// taken in `span`. Fails, recording nothing, when `encoded` is not a
    /// JSON object.
    pub fn measure_encoded(
        &self,
        value: A::Measurement,
        encoded: &[u8],
        span: Option<&SpanContext>,
    ) -> Result<(), DecodeError> {
        if !A::accepts(&self.config, value) {
            return Ok(());
        }
        let span = exemplar::sampled(span);
        let known = |e: &Encoding<A>| {
            let m = Measurement {
                value,
                attrs: &e.attrs,
                span,
            };
            if !self.update(&e.series, m) {
                self.overflow(Measurement {
                    attrs: &e.series.attributes,
                    ..m
                });
            }
        };
        let hash = attributes::hash_encoded(encoded);
        if let Some(e) = find_encoded(&self.read_encodings(hash), hash, encoded) {
            known(e);
            return Ok(());
        }
        let attrs = attributes::decode(encoded)?;
        let mut encodings = self.write_encodings(hash);
        if let Some(e) = find_encoded(&encodings, hash, encoded) {
            known(e);
            return Ok(());
        }
        let m = Measurement {
            value,
            attrs: &attrs,
            span,
        };
        let series = self.insert(m, attributes::canonical(&attrs));
        if self.reserve_encoding() {
            let attrs = match series.overflow {
                true => attrs.into(),
                false => Box::default(),
            };
            encodings.entry(hash).or_default().push(Encoding {
                bytes: encoded.into(),
                series,
                attrs,
            });
        }
        Ok(())
    }

    /// Adds `m` to the series of `set`, unique keys, making it unless
    /// another thread has, or to the overflow series beyond the limit. The
    /// series `m` went to.
    fn insert(&self, m: Measurement<'_, A::Measurement>, set: Box<[KeyValue]>) -> Arc<Series<A>> {
        let hash = attributes::hash(&set);
        let mut shard = self.write(hash);
        if let Some(series) = find(&shard, hash, &set) {
            if self.update(series, m) {
                return series.clone();
            }
            drop(shard);
            return self.overflow(m);
        }
        if !self.reserve() {
            drop(shard);
            return self.overflow(m);
        }
        let series = Arc::new(Series::new(&self.config, set, false));
        series.update(&self.config, m);
        shard.entry(hash).or_default().push(series.clone());
        series
    }

    fn reserve_encoding(&self) -> bool {
        self.encoded
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.encoding_limit).then_some(n + 1)
            })
            .is_ok()
    }

    /// Counts a new series against the limit.
    fn reserve(&self) -> bool {
        self.series
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.limit).then_some(n + 1)
            })
            .is_ok()
    }

    /// Adds `m` to the overflow series, which it returns.
    fn overflow(&self, m: Measurement<'_, A::Measurement>) -> Arc<Series<A>> {
        let overflow = self.overflow.read().unwrap_or_else(|p| p.into_inner());
        if let Some(series) = &*overflow {
            series.update(&self.config, m);
            return series.clone();
        }
        drop(overflow);
        let mut overflow = self.overflow.write().unwrap_or_else(|p| p.into_inner());
        let series = overflow.get_or_insert_with(|| {
            let set = Box::new([KeyValue::new(OVERFLOW_ATTRIBUTE, true)]);
            Arc::new(Series::new(&self.config, set, true))
        });
        series.update(&self.config, m);
        series.clone()
    }

    /// A point per series measured since the previous collection, from
    /// then (or its last point, for one idle since) to `time`, starting the
    /// series over. A series not measured is kept idle or dropped, freeing
    /// its place under the limit, and the encodings of the overflow series
    /// with it.
    pub fn collect(&self, time: SystemTime) -> Vec<Point<A::Value>> {
        let mut points = Vec::new();
        let config = &self.config;
        let start = std::mem::replace(
            &mut *self.start.lock().unwrap_or_else(|p| p.into_inner()),
            time,
        );
        // Held throughout, so no measurement reaches a series through
        // its encoding as it is dropped.
        let mut encodings: Vec<_> = (self.encodings.iter())
            .map(|e| e.write().unwrap_or_else(|p| p.into_inner()))
            .collect();
        let mut dropped = false;
        for shard in &self.shards {
            let mut shard = shard.write().unwrap_or_else(|p| p.into_inner());
            shard.retain(|_, list| {
                list.retain(|s| {
                    if s.measured.swap(false, Ordering::Relaxed) {
                        points.push(s.point(config, start, time));
                        return true;
                    }
                    if A::KEEP_IDLE && self.idle(s, start) {
                        return true;
                    }
                    self.series.fetch_sub(1, Ordering::Relaxed);
                    s.dropped.store(true, Ordering::Relaxed);
                    dropped = true;
                    false
                });
                !list.is_empty()
            });
        }
        let mut overflow = self.overflow.write().unwrap_or_else(|p| p.into_inner());
        if let Some(s) = overflow.take_if(|s| !s.measured.swap(false, Ordering::Relaxed)) {
            s.dropped.store(true, Ordering::Relaxed);
            dropped = true;
        } else if let Some(s) = &*overflow {
            points.push(s.point(config, start, time));
        }
        drop(overflow);
        if dropped {
            for shard in &mut encodings {
                shard.retain(|_, list| {
                    list.retain(|e| {
                        let s = &e.series;
                        let keep = !s.dropped.load(Ordering::Relaxed) && !s.overflow;
                        if !keep {
                            self.encoded.fetch_sub(1, Ordering::Relaxed);
                        }
                        keep
                    });
                    !list.is_empty()
                });
            }
        }
        points
    }

    /// Whether `series`, not measured since `start`, is kept idle.
    fn idle(&self, series: &Series<A>, start: SystemTime) -> bool {
        if series.idle.load(Ordering::Relaxed) {
            return true;
        }
        let kept = self
            .idle
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < self.limit).then_some(n + 1)
            });
        if kept.is_err() {
            return false;
        }
        series.idle.store(true, Ordering::Relaxed);
        self.series.fetch_sub(1, Ordering::Relaxed);
        let mut since = series.since.lock().unwrap_or_else(|p| p.into_inner());
        since.get_or_insert(start);
        true
    }

    /// Series kept, the overflow series included.
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        let shards = self.shards.iter();
        let series: usize = shards
            .map(|s| s.read().unwrap().values().map(Vec::len).sum::<usize>())
            .sum();
        series + usize::from(self.overflow.read().unwrap().is_some())
    }

    /// Whether `attrs` find their series under a read lock.
    #[cfg(test)]
    pub(super) fn finds(&self, attrs: &[KeyValue]) -> bool {
        self.with_series(attrs, |_| ()).is_some()
    }

    /// Encodings remembered.
    #[cfg(test)]
    pub(super) fn encodings(&self) -> usize {
        self.encoded.load(Ordering::Relaxed)
    }

    fn read(&self, hash: u64) -> RwLockReadGuard<'_, Shard<A>> {
        let shard = &self.shards[shard_of(hash)];
        shard.read().unwrap_or_else(|p| p.into_inner())
    }

    fn write(&self, hash: u64) -> RwLockWriteGuard<'_, Shard<A>> {
        let shard = &self.shards[shard_of(hash)];
        shard.write().unwrap_or_else(|p| p.into_inner())
    }

    fn read_encodings(&self, hash: u64) -> RwLockReadGuard<'_, Encodings<A>> {
        let shard = &self.encodings[shard_of(hash)];
        shard.read().unwrap_or_else(|p| p.into_inner())
    }

    fn write_encodings(&self, hash: u64) -> RwLockWriteGuard<'_, Encodings<A>> {
        let shard = &self.encodings[shard_of(hash)];
        shard.write().unwrap_or_else(|p| p.into_inner())
    }
}

fn shard_of(hash: u64) -> usize {
    (hash >> 59) as usize & (SHARDS - 1)
}

fn find<'a, A>(shard: &'a Shard<A>, hash: u64, attrs: &[KeyValue]) -> Option<&'a Arc<Series<A>>> {
    let list = shard.get(&hash)?;
    list.iter().find(|s| attributes::same(&s.attributes, attrs))
}

fn find_encoded<'a, A>(
    shard: &'a Encodings<A>,
    hash: u64,
    encoded: &[u8],
) -> Option<&'a Encoding<A>> {
    let list = shard.get(&hash)?;
    list.iter().find(|e| *e.bytes == *encoded)
}
