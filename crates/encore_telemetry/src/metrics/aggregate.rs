//! What one series keeps: sums, last values, histograms.

use std::fmt::Debug;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use super::exemplar::Slots;
use super::NumberValue;

/// The numbers instruments record.
pub(crate) trait Number:
    Copy + PartialOrd + Default + Debug + Send + Sync + 'static
{
    /// An atomic holding one.
    type Cell: Debug + Send + Sync;

    fn cell(self) -> Self::Cell;
    fn load(cell: &Self::Cell) -> Self;
    fn store(cell: &Self::Cell, v: Self);
    fn add(cell: &Self::Cell, v: Self);
    /// The value, leaving zero.
    fn take(cell: &Self::Cell) -> Self;
    fn swap(cell: &Self::Cell, v: Self) -> Self;
    fn is_negative(self) -> bool;
    fn is_finite(self) -> bool {
        true
    }
    /// The change from `previous` to `self`, totals of a sum.
    fn delta(self, previous: Self) -> Self;
    fn value(self) -> NumberValue;
    /// `v` as this type, `None` when it has no value of it.
    fn from_value(v: NumberValue) -> Option<Self>;
}

impl Number for i64 {
    type Cell = AtomicI64;

    fn cell(self) -> AtomicI64 {
        AtomicI64::new(self)
    }
    fn load(cell: &AtomicI64) -> i64 {
        cell.load(Ordering::Relaxed)
    }
    fn store(cell: &AtomicI64, v: i64) {
        cell.store(v, Ordering::Relaxed)
    }
    fn add(cell: &AtomicI64, v: i64) {
        cell.fetch_add(v, Ordering::Relaxed);
    }
    fn take(cell: &AtomicI64) -> i64 {
        cell.swap(0, Ordering::Relaxed)
    }
    fn swap(cell: &AtomicI64, v: i64) -> i64 {
        cell.swap(v, Ordering::Relaxed)
    }
    fn is_negative(self) -> bool {
        self < 0
    }
    fn delta(self, previous: i64) -> i64 {
        self.wrapping_sub(previous)
    }
    fn value(self) -> NumberValue {
        NumberValue::I64(self)
    }
    /// Saturating.
    fn from_value(v: NumberValue) -> Option<i64> {
        Some(match v {
            NumberValue::I64(v) => v,
            NumberValue::U64(v) => i64::try_from(v).unwrap_or(i64::MAX),
            NumberValue::F64(v) => v as i64,
        })
    }
}

impl Number for u64 {
    type Cell = AtomicU64;

    fn cell(self) -> AtomicU64 {
        AtomicU64::new(self)
    }
    fn load(cell: &AtomicU64) -> u64 {
        cell.load(Ordering::Relaxed)
    }
    fn store(cell: &AtomicU64, v: u64) {
        cell.store(v, Ordering::Relaxed)
    }
    fn add(cell: &AtomicU64, v: u64) {
        cell.fetch_add(v, Ordering::Relaxed);
    }
    fn take(cell: &AtomicU64) -> u64 {
        cell.swap(0, Ordering::Relaxed)
    }
    fn swap(cell: &AtomicU64, v: u64) -> u64 {
        cell.swap(v, Ordering::Relaxed)
    }
    fn is_negative(self) -> bool {
        false
    }
    /// A total below `previous` counts from zero: its source restarted.
    fn delta(self, previous: u64) -> u64 {
        self.checked_sub(previous).unwrap_or(self)
    }
    fn value(self) -> NumberValue {
        NumberValue::U64(self)
    }
    /// `None` for a negative value, saturating otherwise.
    fn from_value(v: NumberValue) -> Option<u64> {
        match v {
            NumberValue::I64(v) => u64::try_from(v).ok(),
            NumberValue::U64(v) => Some(v),
            NumberValue::F64(v) => (v >= 0.0).then_some(v as u64),
        }
    }
}

/// An `f64` in an [`AtomicU64`], as its bits.
#[derive(Debug)]
pub(crate) struct F64Cell(AtomicU64);

impl Number for f64 {
    type Cell = F64Cell;

    fn cell(self) -> F64Cell {
        F64Cell(AtomicU64::new(self.to_bits()))
    }
    fn load(cell: &F64Cell) -> f64 {
        f64::from_bits(cell.0.load(Ordering::Relaxed))
    }
    fn store(cell: &F64Cell, v: f64) {
        cell.0.store(v.to_bits(), Ordering::Relaxed)
    }
    fn add(cell: &F64Cell, v: f64) {
        let _ = cell
            .0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |bits| {
                Some((f64::from_bits(bits) + v).to_bits())
            });
    }
    fn take(cell: &F64Cell) -> f64 {
        f64::from_bits(cell.0.swap(0f64.to_bits(), Ordering::Relaxed))
    }
    fn swap(cell: &F64Cell, v: f64) -> f64 {
        f64::from_bits(cell.0.swap(v.to_bits(), Ordering::Relaxed))
    }
    fn is_negative(self) -> bool {
        self < 0.0
    }
    fn is_finite(self) -> bool {
        f64::is_finite(self)
    }
    fn delta(self, previous: f64) -> f64 {
        self - previous
    }
    fn value(self) -> NumberValue {
        NumberValue::F64(self)
    }
    fn from_value(v: NumberValue) -> Option<f64> {
        Some(match v {
            NumberValue::I64(v) => v as f64,
            NumberValue::U64(v) => v as f64,
            NumberValue::F64(v) => v,
        })
    }
}

/// One series' state, updated by measurements and read at collection. An
/// [`Aggregator`](super::Aggregator) serializes collections with
/// measurements.
pub(crate) trait Aggregate: Send + Sync + 'static {
    type Config: Debug + Send + Sync;
    type Measurement: Number;
    /// What a collection reads.
    type Value: Debug + Clone + PartialEq;
    /// Whether a series not measured at a collection keeps its state for
    /// when it is again.
    const KEEP_IDLE: bool = false;

    fn new(config: &Self::Config) -> Self;
    /// Whether `m` is recorded; one that is not makes no series.
    fn accepts(_config: &Self::Config, _m: Self::Measurement) -> bool {
        true
    }
    fn update(&self, config: &Self::Config, m: Self::Measurement);
    /// How a series keeps exemplars.
    fn exemplar_slots(_config: &Self::Config) -> Slots {
        Slots::Sampled(1)
    }
    /// The aligned slot of `m`.
    fn exemplar_bucket(_config: &Self::Config, _m: Self::Measurement) -> usize {
        0
    }
    /// The state since the previous collection, which starts over.
    fn collect(&self, config: &Self::Config) -> Self::Value;
    /// Marks the series' source restarted now: its next point starts over.
    fn restart(&self) {}
    /// When the series' source restarted since the previous collection, if
    /// it did: the start of its next point. Taken.
    fn restarted(&self) -> Option<SystemTime> {
        None
    }
}

/// A sum of measurements: a counter's, monotonic, or an up-down counter's.
#[derive(Debug)]
pub(crate) struct Sum<N: Number>(N::Cell);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SumConfig {
    pub(crate) monotonic: bool,
}

impl<N: Number> Aggregate for Sum<N> {
    type Config = SumConfig;
    type Measurement = N;
    type Value = N;

    fn new(_: &SumConfig) -> Self {
        Sum(N::default().cell())
    }

    /// Drops non-finite measurements, and negative ones of a monotonic sum.
    fn accepts(config: &SumConfig, m: N) -> bool {
        m.is_finite() && !(config.monotonic && m.is_negative())
    }

    fn update(&self, _: &SumConfig, m: N) {
        N::add(&self.0, m);
    }

    fn collect(&self, _: &SumConfig) -> N {
        N::take(&self.0)
    }
}

/// A sum observed as totals: an observable counter's or up-down counter's.
/// The last observation is the total; a collection reads its change since
/// the previous collection. A monotonic sum observed below its last total
/// restarted: it reads the new total, from the time it was observed.
#[derive(Debug)]
pub(crate) struct PrecomputedSum<N: Number> {
    total: N::Cell,
    /// The total at the previous collection.
    previous: N::Cell,
    /// When observed restarted, since the previous collection.
    restarted: Mutex<Option<SystemTime>>,
}

impl<N: Number> Aggregate for PrecomputedSum<N> {
    type Config = SumConfig;
    type Measurement = N;
    type Value = N;
    /// The total observed last, so a series observed again reads its
    /// change since.
    const KEEP_IDLE: bool = true;

    fn new(_: &SumConfig) -> Self {
        PrecomputedSum {
            total: N::default().cell(),
            previous: N::default().cell(),
            restarted: Mutex::new(None),
        }
    }

    /// Drops non-finite totals, and negative ones of a monotonic sum.
    fn accepts(config: &SumConfig, m: N) -> bool {
        m.is_finite() && !(config.monotonic && m.is_negative())
    }

    fn update(&self, config: &SumConfig, m: N) {
        let last = N::swap(&self.total, m);
        if config.monotonic && m < last {
            self.restart();
        }
    }

    fn collect(&self, _: &SumConfig) -> N {
        let total = N::load(&self.total);
        total.delta(N::swap(&self.previous, total))
    }

    /// The next total counts from zero.
    fn restart(&self) {
        N::store(&self.previous, N::default());
        *self.restarted.lock().unwrap_or_else(|p| p.into_inner()) = Some(SystemTime::now());
    }

    fn restarted(&self) -> Option<SystemTime> {
        self.restarted
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
}

/// The last measurement: a gauge's.
#[derive(Debug)]
pub(crate) struct LastValue<N: Number>(N::Cell);

impl<N: Number> Aggregate for LastValue<N> {
    type Config = ();
    type Measurement = N;
    type Value = N;

    fn new(_: &()) -> Self {
        LastValue(N::default().cell())
    }

    fn update(&self, _: &(), m: N) {
        N::store(&self.0, m);
    }

    /// A series not measured since the previous collection is not
    /// collected, so the value is kept.
    fn collect(&self, _: &()) -> N {
        N::load(&self.0)
    }
}

/// The boundaries the OpenTelemetry SDK specification gives explicit-bucket
/// histograms by default.
pub(crate) const DEFAULT_BOUNDARIES: [f64; 15] = [
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0,
];

/// The advisory boundaries semantic conventions give duration histograms in
/// seconds (`http.server.request.duration`, `db.client.operation.duration`).
pub const DURATION_BOUNDARIES: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];

/// The most boundaries an explicit-bucket histogram takes, bounding each
/// point's size; OpenTelemetry sets none. The parser rejects a declaration
/// of more (`encore_parser::validate::MAX_BUCKET_BOUNDARIES`).
pub const MAX_BOUNDARIES: usize = 1000;

/// An explicit-bucket histogram's boundaries.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HistogramConfig {
    boundaries: Arc<[f64]>,
}

impl Default for HistogramConfig {
    fn default() -> Self {
        HistogramConfig {
            boundaries: DEFAULT_BOUNDARIES.into(),
        }
    }
}

impl HistogramConfig {
    /// `None` unless `boundaries` are finite, strictly increasing and at
    /// most [`MAX_BOUNDARIES`].
    pub(crate) fn new(boundaries: &[f64]) -> Option<Self> {
        let valid = boundaries.len() <= MAX_BOUNDARIES
            && boundaries.iter().all(|b| b.is_finite())
            && boundaries.windows(2).all(|w| w[0] < w[1]);
        valid.then(|| HistogramConfig {
            boundaries: boundaries.into(),
        })
    }
}

/// Measurements counted in buckets: bucket `i` holds those in
/// `(boundaries[i-1], boundaries[i]]`, the last those above every boundary.
/// Non-finite measurements are dropped.
#[derive(Debug)]
pub(crate) struct Histogram(Mutex<HistogramValue>);

/// A histogram's state.
#[derive(Debug, Clone, PartialEq)]
pub struct HistogramValue {
    pub boundaries: Arc<[f64]>,
    /// One more than the boundaries.
    pub counts: Vec<u64>,
    pub count: u64,
    pub sum: f64,
    /// `+inf` without measurements.
    pub min: f64,
    /// `-inf` without measurements.
    pub max: f64,
}

impl HistogramValue {
    fn empty(boundaries: &Arc<[f64]>) -> Self {
        HistogramValue {
            boundaries: boundaries.clone(),
            counts: vec![0; boundaries.len() + 1],
            count: 0,
            sum: 0.0,
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
        }
    }
}

impl Aggregate for Histogram {
    type Config = HistogramConfig;
    type Measurement = f64;
    type Value = HistogramValue;

    fn new(config: &HistogramConfig) -> Self {
        Histogram(Mutex::new(HistogramValue::empty(&config.boundaries)))
    }

    fn accepts(_: &HistogramConfig, m: f64) -> bool {
        m.is_finite()
    }

    fn update(&self, config: &HistogramConfig, m: f64) {
        let bucket = Self::exemplar_bucket(config, m);
        let mut h = self.0.lock().unwrap_or_else(|p| p.into_inner());
        h.counts[bucket] += 1;
        h.count += 1;
        h.sum += m;
        h.min = h.min.min(m);
        h.max = h.max.max(m);
    }

    fn exemplar_slots(config: &HistogramConfig) -> Slots {
        Slots::Aligned(config.boundaries.len() + 1)
    }

    /// `m`'s bucket.
    fn exemplar_bucket(config: &HistogramConfig, m: f64) -> usize {
        config.boundaries.partition_point(|b| *b < m)
    }

    fn collect(&self, config: &HistogramConfig) -> HistogramValue {
        let mut h = self.0.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::replace(&mut *h, HistogramValue::empty(&config.boundaries))
    }
}
