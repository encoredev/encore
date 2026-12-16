//! Metric points in the telemetry store, as runtimes export them to the local
//! OTLP receiver: every metric data point kept for [`KEEP_NANOS`].
//!
//! A metric stream (resource, scope, metric) is a row of its own; each data
//! point is stored encoded beside the columns queries read, its attributes in
//! a canonical encoding that names its series.
//!
//! A series has labels: its resource's attributes, its scope's
//! [`SCOPE_NAME`] and [`SCOPE_VERSION`], and its points' attributes, which
//! win over the others of the same key. By default a series is told apart by
//! [`SERVICE_NAME`], [`SCOPE_NAME`] and its points' attributes; its other
//! resource attributes, as a process's [`SERVICE_INSTANCE_ID`], are folded. An app-wide Encore metric — of the scope
//! [`ENCORE_SCOPE`], named as a shared or global metric the app declares —
//! but a gauge is folded across services too. The streams folded into a
//! series, as concurrent recorders' or a restarted process's, each have stats
//! of their own, then combined (see [`group_series`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use encore_migrate::rusqlite::{Row, Transaction, params};
use encore_telemetry::otlp::collector::metrics::v1::ExportMetricsServiceRequest;
use encore_telemetry::otlp::common::v1::{AnyValue, KeyValue, KeyValueList, any_value};
use encore_telemetry::otlp::metrics::v1::{
    Exemplar, ExponentialHistogramDataPoint, HistogramDataPoint, Metric, NumberDataPoint,
    ResourceMetrics, ScopeMetrics, SummaryDataPoint, exemplar, exponential_histogram_data_point,
    metric, number_data_point,
};
use prost::Message;

use super::{TraceStore, TraceStoreError, now_nanos, sample};

/// How long a metric point is kept.
pub const KEEP_NANOS: u64 = 60 * 60 * 1_000_000_000;

/// How many metric points are kept at most, the oldest going first whatever
/// their age: a cumulative export rewrites every series each interval.
const KEEP_POINTS: u64 = 1_000_000;

/// Prune after this many exports.
const GC_EVERY_EXPORTS: u64 = 16;

/// The SDK scope for Encore's app-declared metrics.
pub const ENCORE_SCOPE: &str = encore_telemetry::scope::SDK;

/// The Encore SDK or runtime, including historical SDK scopes.
pub(crate) fn is_encore_scope(scope: &str) -> bool {
    encore_telemetry::scope::is_runtime(scope)
}

/// What kind of data a metric holds: which of OTLP `Metric.data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MetricKind {
    Gauge = 1,
    Sum = 2,
    Histogram = 3,
    ExponentialHistogram = 4,
    Summary = 5,
}

impl MetricKind {
    fn from_i64(n: i64) -> Option<Self> {
        Some(match n {
            1 => Self::Gauge,
            2 => Self::Sum,
            3 => Self::Histogram,
            4 => Self::ExponentialHistogram,
            5 => Self::Summary,
            _ => return None,
        })
    }
}

/// The label of a resource's `service.name`.
pub const SERVICE_NAME: &str = "service.name";

/// The label of a resource's `service.instance.id`.
pub const SERVICE_INSTANCE_ID: &str = "service.instance.id";

/// The label of an instrumentation scope's name.
pub const SCOPE_NAME: &str = "otel.scope.name";

/// The label of an instrumentation scope's version.
pub const SCOPE_VERSION: &str = "otel.scope.version";

/// A metric as one service reports it in one instrumentation scope, or folded
/// across them.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MetricDescriptor {
    /// The resource's `service.name`; empty for an app-wide Encore metric,
    /// several services folded together, or none reported.
    pub service: String,
    /// The instrumentation scope's name; empty for several folded together.
    pub scope: String,
    pub name: String,
    pub kind: MetricKind,
    /// OTLP `AggregationTemporality`; unspecified for gauges and summaries.
    pub temporality: i32,
    pub monotonic: bool,
    pub unit: String,
    pub description: String,
}

impl MetricDescriptor {
    /// Whether it is an app-wide Encore metric, merged across services: of
    /// an Encore SDK scope and named in `app_wide`, the app's shared and
    /// global metrics.
    pub fn merged(&self, app_wide: &BTreeSet<String>) -> bool {
        is_encore_scope(&self.scope) && app_wide.contains(&self.name)
    }

    /// Whether its values add up over time, and across series: a
    /// counter's, a histogram's or a summary's.
    pub fn adds(&self) -> bool {
        match self.kind {
            MetricKind::Sum => self.monotonic,
            MetricKind::Histogram | MetricKind::ExponentialHistogram | MetricKind::Summary => true,
            MetricKind::Gauge => false,
        }
    }

    /// Whether its series are folded across services by default: an
    /// app-wide Encore metric's, but a gauge's, whose values do not add.
    fn across_services(&self, app_wide: &BTreeSet<String>) -> bool {
        self.merged(app_wide) && self.kind != MetricKind::Gauge
    }
}

/// A data point's value.
#[derive(Debug, Clone, PartialEq)]
pub enum PointValue {
    /// A gauge's or a sum's.
    Number(f64),
    /// A histogram's or a summary's.
    Distribution(Distribution),
}

/// The measurements a histogram or summary point aggregated.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Distribution {
    pub count: u64,
    pub sum: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// A histogram's buckets, ordered by bound.
    pub buckets: Vec<Bucket>,
    /// A summary's `(quantile, value)` pairs.
    pub quantiles: Vec<(f64, f64)>,
    /// An exponential histogram's buckets by index, `buckets` drawn from
    /// them.
    pub exponential: Option<Exponential>,
}

/// An exponential histogram's buckets by index at its scale: bucket `i`
/// holds the measurements in `(base^i, base^(i+1)]`, `base` being
/// `2^(2^-scale)`; negative ones the same, negated.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Exponential {
    pub scale: i32,
    pub zero_threshold: f64,
    pub zero_count: u64,
    pub positive: BTreeMap<i64, u64>,
    pub negative: BTreeMap<i64, u64>,
}

impl Exponential {
    fn of(p: &ExponentialHistogramDataPoint) -> Self {
        let indexed = |b: &Option<exponential_histogram_data_point::Buckets>| {
            b.iter()
                .flat_map(|b| {
                    (b.bucket_counts.iter().enumerate())
                        .map(|(i, count)| (b.offset as i64 + i as i64, *count))
                })
                .collect()
        };
        Exponential {
            scale: p.scale,
            zero_threshold: p.zero_threshold,
            zero_count: p.zero_count,
            positive: indexed(&p.positive),
            negative: indexed(&p.negative),
        }
    }

    /// At `scale`, if less than its own: each bucket's measurements in the
    /// one holding it.
    fn downscaled(&self, scale: i32) -> Exponential {
        let by = self.scale.saturating_sub(scale).clamp(0, 63) as u32;
        let shifted = |buckets: &BTreeMap<i64, u64>| {
            let mut out = BTreeMap::new();
            for (index, count) in buckets {
                *out.entry(index >> by).or_insert(0) += count;
            }
            out
        };
        Exponential {
            scale: self.scale - by as i32,
            positive: shifted(&self.positive),
            negative: shifted(&self.negative),
            ..self.clone()
        }
    }

    /// Both at the lesser of their scales.
    fn common(&self, other: &Exponential) -> (Exponential, Exponential) {
        let scale = self.scale.min(other.scale);
        (self.downscaled(scale), other.downscaled(scale))
    }

    /// Adds `other`'s measurements to these, at the lesser scale.
    fn merge(&self, other: &Exponential) -> Exponential {
        let (mut a, b) = self.common(other);
        a.zero_threshold = a.zero_threshold.max(b.zero_threshold);
        a.zero_count += b.zero_count;
        for (index, count) in b.positive {
            *a.positive.entry(index).or_insert(0) += count;
        }
        for (index, count) in b.negative {
            *a.negative.entry(index).or_insert(0) += count;
        }
        a
    }

    /// The measurements made since `earlier`, at the lesser scale; `None`
    /// when `earlier` has measurements these do not.
    fn since(&self, earlier: &Exponential) -> Option<Exponential> {
        let (mut a, b) = self.common(earlier);
        a.zero_count = a.zero_count.checked_sub(b.zero_count)?;
        for (later, before) in [(&mut a.positive, b.positive), (&mut a.negative, b.negative)] {
            for (index, count) in before.into_iter().filter(|(_, c)| *c > 0) {
                let bucket = later.get_mut(&index)?;
                *bucket = bucket.checked_sub(count)?;
            }
        }
        Some(a)
    }

    /// Its buckets, ordered by bound: the negative ones, the zero bucket,
    /// the positive ones.
    fn buckets(&self) -> Vec<Bucket> {
        let base = 2f64.powf(2f64.powi(-self.scale));
        let bound = |index: i64| base.powf(index as f64);
        let mut buckets = Vec::new();
        for (index, count) in self.negative.iter().rev() {
            buckets.push(Bucket {
                lower: -bound(index + 1),
                upper: -bound(*index),
                count: *count,
            });
        }
        if self.zero_count > 0 {
            buckets.push(Bucket {
                lower: -self.zero_threshold,
                upper: self.zero_threshold,
                count: self.zero_count,
            });
        }
        for (index, count) in &self.positive {
            buckets.push(Bucket {
                lower: bound(*index),
                upper: bound(index + 1),
                count: *count,
            });
        }
        buckets
    }
}

/// A histogram bucket: the measurements in `(lower, upper]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bucket {
    pub lower: f64,
    pub upper: f64,
    pub count: u64,
}

impl Distribution {
    /// The `q` quantile (0 to 1): a summary's own, else estimated from the
    /// buckets, linearly within the bucket it falls in and bounded by the
    /// minimum and maximum. `None` without either.
    pub fn quantile(&self, q: f64) -> Option<f64> {
        if let Some((_, value)) = self.quantiles.iter().find(|(at, _)| *at == q) {
            return Some(*value);
        }
        let total: u64 = self.buckets.iter().map(|b| b.count).sum();
        if total == 0 {
            return None;
        }
        let rank = q * total as f64;
        let mut below = 0u64;
        for bucket in self.buckets.iter().filter(|b| b.count > 0) {
            if (below + bucket.count) as f64 >= rank {
                let lower = finite(bucket.lower).or(self.min).unwrap_or(bucket.upper);
                let upper = finite(bucket.upper).or(self.max).unwrap_or(lower);
                let lower = self.min.map_or(lower, |min| lower.max(min));
                let upper = self.max.map_or(upper, |max| upper.min(max));
                let within = (rank - below as f64) / bucket.count as f64;
                return Some(lower + (upper - lower).max(0.0) * within);
            }
            below += bucket.count;
        }
        self.max
    }

    /// Adds `other`'s measurements to these. Exponential histograms' buckets
    /// are added at the lesser scale, others' with the same bounds; a
    /// summary's quantiles do not add, and are dropped.
    pub fn merge(&mut self, other: &Distribution) {
        self.count += other.count;
        self.sum = match (self.sum, other.sum) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        };
        self.min = min_of(self.min, other.min, f64::min);
        self.max = min_of(self.max, other.max, f64::max);
        self.quantiles.clear();
        match (self.exponential.take(), &other.exponential) {
            (Some(a), Some(b)) => {
                let merged = a.merge(b);
                self.buckets = merged.buckets();
                self.exponential = Some(merged);
                return;
            }
            // The empty distribution of a window with no measurements.
            (None, Some(b)) if self.buckets.is_empty() => {
                self.buckets = other.buckets.clone();
                self.exponential = Some(b.clone());
                return;
            }
            (Some(a), None) if other.buckets.is_empty() => {
                self.exponential = Some(a);
                return;
            }
            _ => {}
        }
        for bucket in &other.buckets {
            match self
                .buckets
                .iter_mut()
                .find(|b| b.lower == bucket.lower && b.upper == bucket.upper)
            {
                Some(b) => b.count += bucket.count,
                None => self.buckets.push(*bucket),
            }
        }
        self.buckets.sort_by(|a, b| {
            (a.lower, a.upper)
                .partial_cmp(&(b.lower, b.upper))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
}

impl Distribution {
    /// The measurements made since `earlier`, a point of the same series:
    /// counts and sums subtracted, its minimum and maximum kept as bounds;
    /// exponential histograms' buckets at the lesser scale. `None` when
    /// `earlier` has measurements these do not, as after a reset, or other
    /// buckets.
    pub fn since(&self, earlier: &Distribution) -> Option<Distribution> {
        let count = self.count.checked_sub(earlier.count)?;
        let (buckets, exponential) = match (&self.exponential, &earlier.exponential) {
            (Some(later), Some(before)) => {
                let since = later.since(before)?;
                (since.buckets(), Some(since))
            }
            _ => {
                let mut buckets = self.buckets.clone();
                for before in &earlier.buckets {
                    let bucket = buckets
                        .iter_mut()
                        .find(|b| b.lower == before.lower && b.upper == before.upper)?;
                    bucket.count = bucket.count.checked_sub(before.count)?;
                }
                (buckets, None)
            }
        };
        Some(Distribution {
            count,
            sum: self.sum.map(|sum| sum - earlier.sum.unwrap_or(0.0)),
            min: self.min,
            max: self.max,
            buckets,
            quantiles: Vec::new(),
            exponential,
        })
    }
}

fn finite(x: f64) -> Option<f64> {
    x.is_finite().then_some(x)
}

fn min_of(a: Option<f64>, b: Option<f64>, f: fn(f64, f64) -> f64) -> Option<f64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(f(a, b)),
        (a, b) => a.or(b),
    }
}

/// A measurement a point aggregated, with the span it was made in.
#[derive(Debug, Clone, PartialEq)]
pub struct ExemplarRow {
    pub time_unix_nanos: u64,
    pub value: Option<f64>,
    pub trace_id: Option<Vec<u8>>,
    pub span_id: Option<Vec<u8>>,
}

/// A stored data point.
#[derive(Debug, Clone, PartialEq)]
pub struct PointRow {
    pub start_unix_nanos: u64,
    pub time_unix_nanos: u64,
    /// `None` for a point flagged as having no recorded value.
    pub value: Option<PointValue>,
    pub exemplars: Vec<ExemplarRow>,
}

/// A metric in the metric list: every series of the name, kind and unit,
/// whichever services and instrumentation scopes record it, folded into one.
#[derive(Debug, Clone, PartialEq)]
pub struct MetricSummaryRow {
    /// Its service the only one recording it and not an app-wide Encore
    /// metric's, else empty; its scope the only one recording it, else
    /// empty.
    pub metric: MetricDescriptor,
    /// The services recording it, sorted.
    pub services: Vec<String>,
    /// The instrumentation scopes recording it, sorted.
    pub scopes: Vec<String>,
    /// Its series as [`TraceStore::get_metric`] reads them by default.
    pub series_count: u64,
    /// Those series' labels: their points' attributes, and their service and
    /// scope where those tell them apart; sorted by key.
    pub attributes: Vec<SeriesAttribute>,
    /// Its series' stats over the window, folded together.
    pub stats: WindowStats,
}

/// A label a metric's series are told apart by.
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesAttribute {
    pub key: String,
    /// How many series carry it.
    pub series: u64,
    /// Its values as [`sample`] cuts them, with how many series carry
    /// each, the most carried first.
    pub values: Vec<(String, u64)>,
    /// How many values it has.
    pub distinct: u64,
}

/// One series of a metric: its stats over a window and, if asked for, its
/// points in it, oldest first.
#[derive(Debug, Clone, PartialEq)]
pub struct SeriesRow {
    /// Its service and scope the only ones recording the metric, else
    /// empty; no service for an app-wide Encore metric.
    pub metric: MetricDescriptor,
    /// The services recording the metric, sorted.
    pub services: Vec<String>,
    /// The instrumentation scopes recording the metric, sorted.
    pub scopes: Vec<String>,
    /// The labels it is told apart by, sorted by key; values as text.
    pub labels: Vec<(String, String)>,
    pub stats: WindowStats,
    pub points: Vec<PointRow>,
}

/// A metric's points of one label set as stored, oldest first.
struct Stream {
    /// Its service's and scope's.
    metric: MetricDescriptor,
    /// Every label, sorted by key.
    labels: Vec<(String, String)>,
    /// The labels a series is told apart by by default, sorted by key:
    /// [`SERVICE_NAME`], [`SCOPE_NAME`] and the points' attributes.
    identity: Vec<(String, String)>,
    points: Vec<PointRow>,
}

/// How far before a [`Window`] its points are read from at least: more
/// than an export interval.
const LOOK_BACK_NANOS: u64 = 60 * 1_000_000_000;

/// The most equal spans a trend splits a [`Window`] into.
pub const MAX_TREND_BUCKETS: u32 = 200;

/// The stretch of time stats are over: after `from_unix_nanos`, up to and
/// including `to_unix_nanos`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Window {
    pub from_unix_nanos: u64,
    pub to_unix_nanos: u64,
    /// How many equal spans a trend splits it into; 0 for no trend.
    pub buckets: u32,
}

impl Window {
    /// The `span` nanoseconds up to now, its trend in at most
    /// [`MAX_TREND_BUCKETS`] spans.
    pub fn last(span: u64, buckets: u32) -> Self {
        let now = now_nanos();
        Window {
            from_unix_nanos: now.saturating_sub(span),
            to_unix_nanos: now,
            buckets: buckets.min(MAX_TREND_BUCKETS),
        }
    }

    pub fn secs(&self) -> f64 {
        self.to_unix_nanos.saturating_sub(self.from_unix_nanos) as f64 / 1e9
    }

    /// The seconds of it points are kept for: at most [`KEEP_NANOS`] up to
    /// its end.
    pub fn kept_secs(&self) -> f64 {
        let span = self.to_unix_nanos.saturating_sub(self.from_unix_nanos);
        span.min(KEEP_NANOS) as f64 / 1e9
    }

    fn contains(&self, time: u64) -> bool {
        time > self.from_unix_nanos && time <= self.to_unix_nanos
    }

    /// The trend span `time` falls in.
    fn bucket(&self, time: u64) -> Option<usize> {
        let span = self.to_unix_nanos.checked_sub(self.from_unix_nanos)?;
        if self.buckets == 0 || span == 0 || !self.contains(time) {
            return None;
        }
        let at = (time - self.from_unix_nanos - 1) as u128 * self.buckets as u128 / span as u128;
        Some((at as usize).min(self.buckets as usize - 1))
    }

    /// Where to read points from: a window, and at least
    /// [`LOOK_BACK_NANOS`], earlier, so a cumulative metric's first increase
    /// in it has a point to be measured from.
    fn read_from(&self) -> u64 {
        let span = self.to_unix_nanos.saturating_sub(self.from_unix_nanos);
        self.from_unix_nanos
            .saturating_sub(span.max(LOOK_BACK_NANOS))
    }
}

/// What a series' points in a [`Window`] say. A counter's and a
/// histogram's add up across series; a gauge's and an up-down counter's
/// are of the series' points added up.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowStats {
    /// A counter's increase, a reset counted from zero.
    pub increase: Option<f64>,
    /// The measurements a histogram or summary made, its minimum and
    /// maximum bounds rather than its own.
    pub distribution: Option<Distribution>,
    /// A gauge's or up-down counter's newest value, and its least and
    /// greatest.
    pub last: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// For each of the window's equal spans, oldest first: a counter's
    /// increase, a histogram's measurement count, or a gauge's or up-down
    /// counter's newest value, held over a span with none and NaN before
    /// the first.
    pub trend: Vec<f64>,
    /// The greatest of the exemplars made in a span.
    pub exemplar: Option<ExemplarRow>,
}

impl WindowStats {
    /// How much the series did: a counter's increase, a histogram's
    /// measurement count; 0 for a gauge's or up-down counter's.
    pub fn activity(&self) -> f64 {
        self.increase
            .or(self.distribution.as_ref().map(|d| d.count as f64))
            .unwrap_or(0.0)
    }

    /// Adds `other`'s increase, measurements, trend and exemplar to these.
    fn add(&mut self, other: WindowStats) {
        self.increase = min_of(self.increase, other.increase, |a, b| a + b);
        self.distribution = match (self.distribution.take(), other.distribution) {
            (Some(mut a), Some(b)) => {
                a.merge(&b);
                Some(a)
            }
            (a, b) => a.or(b),
        };
        if self.trend.len() < other.trend.len() {
            self.trend.resize(other.trend.len(), 0.0);
        }
        for (a, b) in self.trend.iter_mut().zip(other.trend) {
            *a += b;
        }
        self.exemplar = greatest(self.exemplar.take(), other.exemplar);
    }
}

/// Of `a` and `b`, the exemplar of the greater value.
fn greatest(a: Option<ExemplarRow>, b: Option<ExemplarRow>) -> Option<ExemplarRow> {
    match (a, b) {
        (Some(a), Some(b)) if b.value > a.value => Some(b),
        (a, b) => a.or(b),
    }
}

/// Which series to read.
#[derive(Debug, Clone, Default)]
pub struct MetricQuery {
    /// Only this checkout's. `None` reads every checkout sharing the database.
    pub workspace: Option<String>,
    pub name: String,
    /// Only series with each of these labels, valued so.
    pub labels: Vec<(String, String)>,
    /// What the stats are over, and the points kept are in.
    pub window: Window,
    /// Series folded together but for these label keys. `None` tells them
    /// apart by [`SERVICE_NAME`], [`SCOPE_NAME`] and their points'
    /// attributes, an app-wide Encore metric's but a gauge's folded across
    /// services.
    pub group_by: Option<Vec<String>>,
    /// Keep each series' points in the window, not only its stats.
    pub points: bool,
    /// The app's shared and global metrics, whose series of the scope
    /// [`ENCORE_SCOPE`] are merged across services.
    pub app_wide: BTreeSet<String>,
}

/// A point about to be stored.
struct NewPoint {
    attributes: Vec<u8>,
    start: u64,
    time: u64,
    value: Option<f64>,
    count: Option<u64>,
    sum: Option<f64>,
    min: Option<f64>,
    max: Option<f64>,
    point: Vec<u8>,
    exemplars: Vec<Exemplar>,
}

impl NewPoint {
    fn number(p: &NumberDataPoint) -> Self {
        let mut p = p.clone();
        let attributes = canonical(std::mem::take(&mut p.attributes));
        let exemplars = std::mem::take(&mut p.exemplars);
        NewPoint {
            attributes,
            start: p.start_time_unix_nano,
            time: p.time_unix_nano,
            value: number(p.value.as_ref()),
            count: None,
            sum: None,
            min: None,
            max: None,
            point: p.encode_to_vec(),
            exemplars,
        }
    }

    fn histogram(p: &HistogramDataPoint) -> Self {
        let mut p = p.clone();
        let attributes = canonical(std::mem::take(&mut p.attributes));
        let exemplars = std::mem::take(&mut p.exemplars);
        NewPoint {
            attributes,
            start: p.start_time_unix_nano,
            time: p.time_unix_nano,
            value: None,
            count: Some(p.count),
            sum: p.sum,
            min: p.min,
            max: p.max,
            point: p.encode_to_vec(),
            exemplars,
        }
    }

    fn exponential(p: &ExponentialHistogramDataPoint) -> Self {
        let mut p = p.clone();
        let attributes = canonical(std::mem::take(&mut p.attributes));
        let exemplars = std::mem::take(&mut p.exemplars);
        NewPoint {
            attributes,
            start: p.start_time_unix_nano,
            time: p.time_unix_nano,
            value: None,
            count: Some(p.count),
            sum: p.sum,
            min: p.min,
            max: p.max,
            point: p.encode_to_vec(),
            exemplars,
        }
    }

    fn summary(p: &SummaryDataPoint) -> Self {
        let mut p = p.clone();
        let attributes = canonical(std::mem::take(&mut p.attributes));
        NewPoint {
            attributes,
            start: p.start_time_unix_nano,
            time: p.time_unix_nano,
            value: None,
            count: Some(p.count),
            sum: Some(p.sum),
            min: None,
            max: None,
            point: p.encode_to_vec(),
            exemplars: Vec::new(),
        }
    }
}

fn number(value: Option<&number_data_point::Value>) -> Option<f64> {
    match value? {
        number_data_point::Value::AsDouble(v) => Some(*v),
        number_data_point::Value::AsInt(v) => Some(*v as f64),
    }
}

/// `attributes` sorted by key, encoded: equal for equal sets.
fn canonical(mut attributes: Vec<KeyValue>) -> Vec<u8> {
    attributes.sort_by(|a, b| a.key.cmp(&b.key));
    KeyValueList { values: attributes }.encode_to_vec()
}

/// Whether a histogram point's buckets fit its bounds: none, or one more.
fn buckets_fit(p: &HistogramDataPoint) -> bool {
    p.bucket_counts.is_empty() || p.bucket_counts.len() == p.explicit_bounds.len() + 1
}

/// What a metric holds: its kind, temporality, monotonicity, and points.
fn data(metric: &Metric) -> Option<(MetricKind, i32, bool, Vec<NewPoint>)> {
    Some(match metric.data.as_ref()? {
        metric::Data::Gauge(g) => (
            MetricKind::Gauge,
            0,
            false,
            g.data_points.iter().map(NewPoint::number).collect(),
        ),
        metric::Data::Sum(s) => (
            MetricKind::Sum,
            s.aggregation_temporality,
            s.is_monotonic,
            s.data_points.iter().map(NewPoint::number).collect(),
        ),
        metric::Data::Histogram(h) => (
            MetricKind::Histogram,
            h.aggregation_temporality,
            false,
            h.data_points
                .iter()
                .filter(|p| buckets_fit(p))
                .map(NewPoint::histogram)
                .collect(),
        ),
        metric::Data::ExponentialHistogram(h) => (
            MetricKind::ExponentialHistogram,
            h.aggregation_temporality,
            false,
            h.data_points.iter().map(NewPoint::exponential).collect(),
        ),
        metric::Data::Summary(s) => (
            MetricKind::Summary,
            0,
            false,
            s.data_points.iter().map(NewPoint::summary).collect(),
        ),
    })
}

impl TraceStore {
    /// Stores the metric points of an export from the checkout `workspace`,
    /// occasionally pruning old ones. A metric with no data is left out.
    pub fn insert_metrics(
        &self,
        workspace: &str,
        request: &ExportMetricsServiceRequest,
    ) -> Result<(), TraceStoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for rm in &request.resource_metrics {
            insert_resource_metrics(&tx, workspace, rm)?;
        }
        tx.commit()?;
        drop(conn);

        if self
            .inner
            .metric_exports
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(GC_EVERY_EXPORTS)
        {
            self.gc_metrics()?;
        }
        Ok(())
    }

    /// Deletes metric points older than [`KEEP_NANOS`], and all but the
    /// newest [`KEEP_POINTS`], and the series and metrics left with none.
    pub fn gc_metrics(&self) -> Result<(), TraceStoreError> {
        self.gc_metrics_over(KEEP_POINTS)
    }

    fn gc_metrics_over(&self, keep_points: u64) -> Result<(), TraceStoreError> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let cutoff = now_nanos().saturating_sub(KEEP_NANOS);
        tx.execute(
            "CREATE TEMP TABLE IF NOT EXISTS gc_metric_points (id INTEGER PRIMARY KEY)",
            [],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO gc_metric_points
                 SELECT id FROM metric_points WHERE time_unix_nanos < ?1",
            params![cutoff as i64],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO gc_metric_points
                 SELECT id FROM metric_points
                 ORDER BY time_unix_nanos DESC, id DESC LIMIT -1 OFFSET ?1",
            params![keep_points as i64],
        )?;
        tx.execute(
            "DELETE FROM metric_exemplars WHERE point_id IN (SELECT id FROM gc_metric_points)",
            [],
        )?;
        tx.execute(
            "DELETE FROM metric_points WHERE id IN (SELECT id FROM gc_metric_points)",
            [],
        )?;
        tx.execute("DELETE FROM gc_metric_points", [])?;
        tx.execute(
            "DELETE FROM metric_series WHERE NOT EXISTS
                 (SELECT 1 FROM metric_points p
                  WHERE p.metric_id = metric_series.metric_id
                        AND p.attributes = metric_series.attributes)",
            [],
        )?;
        delete_unused_metrics(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// The metrics stored, every checkout's or only `workspace`'s: each name
    /// of each kind and unit once for each service recording it, whichever
    /// scopes, but once for an app-wide Encore metric's series (see
    /// [`MetricDescriptor::merged`]) whichever services; with its series'
    /// stats over `window` folded together. Ordered by name, then service.
    pub fn list_metrics(
        &self,
        workspace: Option<&str>,
        app_wide: &BTreeSet<String>,
        window: &Window,
    ) -> Result<Vec<MetricSummaryRow>, TraceStoreError> {
        // Keep the series and point reads on the same snapshot during exports and GC.
        let mut reader = self.reader();
        let conn = reader.transaction()?;
        let mut stmt = conn.prepare(
            "SELECT m.service_name, m.scope_name, m.name, m.kind, m.temporality, m.monotonic,
                    m.unit, m.description, s.attributes
             FROM metric_series s JOIN metrics m ON m.id = s.metric_id
             WHERE ?1 IS NULL OR m.workspace = ?1",
        )?;
        let stored = stmt
            .query_map(params![workspace], |row| {
                Ok((descriptor(row, 0)?, row.get::<_, Vec<u8>>(8)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        /// A metric being listed.
        #[derive(Default)]
        struct Listed {
            description: String,
            services: BTreeSet<String>,
            scopes: BTreeSet<String>,
            series: BTreeSet<Vec<(String, String)>>,
            /// Its series' point attribute keys.
            point_keys: BTreeSet<String>,
        }
        // By whether it is an app-wide Encore metric's, and its row's key.
        let mut listed: BTreeMap<(bool, MetricDescriptor), Listed> = BTreeMap::new();
        for (metric, attributes) in stored {
            let key = (metric.merged(app_wide), row_key(&metric, app_wide));
            let entry = listed.entry(key).or_default();
            if entry.description.is_empty() {
                entry.description = metric.description.clone();
            }
            let attributes = attribute_text(&attributes)?;
            entry
                .point_keys
                .extend(attributes.iter().map(|(k, _)| k.clone()));
            let identity = identity(&metric, &attributes);
            entry
                .series
                .insert(default_labels(identity, &metric, app_wide));
            if !metric.service.is_empty() {
                entry.services.insert(metric.service);
            }
            entry.scopes.insert(metric.scope);
        }

        let streams = read_streams(&conn, None, workspace, &[], window.read_from())?;
        let (merged, own): (Vec<_>, Vec<_>) =
            streams.into_iter().partition(|s| s.metric.merged(app_wide));
        let mut stats: BTreeMap<(bool, MetricDescriptor), WindowStats> =
            group_series(merged, app_wide, Some(&[]), window, false)
                .into_iter()
                .map(|s| ((true, listed_key(&s.metric)), s.stats))
                .collect();
        let by_service = [SERVICE_NAME.to_string()];
        stats.extend(
            group_series(own, app_wide, Some(&by_service), window, false)
                .into_iter()
                .map(|s| {
                    let service = s
                        .labels
                        .iter()
                        .find(|(k, _)| k == SERVICE_NAME)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default();
                    let key = MetricDescriptor {
                        service,
                        ..listed_key(&s.metric)
                    };
                    ((false, key), s.stats)
                }),
        );

        let mut rows: Vec<MetricSummaryRow> = listed
            .into_iter()
            .map(|(key, entry)| MetricSummaryRow {
                stats: stats.remove(&key).unwrap_or_default(),
                metric: MetricDescriptor {
                    scope: only(&entry.scopes),
                    description: entry.description,
                    ..key.1
                },
                services: entry.services.into_iter().collect(),
                scopes: entry.scopes.into_iter().collect(),
                series_count: entry.series.len() as u64,
                attributes: series_attributes(&entry.series, &entry.point_keys),
            })
            .collect();
        rows.sort_by(|a, b| (&a.metric.name, &a.metric).cmp(&(&b.metric.name, &b.metric)));
        Ok(rows)
    }

    /// The series of the metric `query` names, with their stats over its
    /// window and, if it asks, their points in it; ordered by metric (each
    /// kind and unit of the name), then the most active first, then labels.
    /// Series folded together add up, but for gauges' of different services
    /// or scopes by default: their values do not add.
    pub fn get_metric(&self, query: &MetricQuery) -> Result<Vec<SeriesRow>, TraceStoreError> {
        let mut reader = self.reader();
        let conn = reader.transaction()?;
        let streams = read_streams(
            &conn,
            Some(&query.name),
            query.workspace.as_deref(),
            &query.labels,
            query.window.read_from(),
        )?;
        Ok(group_series(
            streams,
            &query.app_wide,
            query.group_by.as_deref(),
            &query.window,
            query.points,
        ))
    }
}

/// A metric's key in the metric list: of no one service or scope, and
/// whatever its description.
fn listed_key(metric: &MetricDescriptor) -> MetricDescriptor {
    MetricDescriptor {
        service: String::new(),
        scope: String::new(),
        description: String::new(),
        ..metric.clone()
    }
}

/// A metric's key in the metric list: [`listed_key`], of its service unless
/// it is app-wide.
fn row_key(metric: &MetricDescriptor, app_wide: &BTreeSet<String>) -> MetricDescriptor {
    MetricDescriptor {
        service: match metric.merged(app_wide) {
            true => String::new(),
            false => metric.service.clone(),
        },
        ..listed_key(metric)
    }
}

/// The labels of `series`: each of `point_keys`, the points' attributes, and
/// each other but those every series carries with one value.
fn series_attributes(
    series: &BTreeSet<Vec<(String, String)>>,
    point_keys: &BTreeSet<String>,
) -> Vec<SeriesAttribute> {
    let mut keys: BTreeMap<&str, BTreeMap<&str, u64>> = BTreeMap::new();
    for labels in series {
        for (key, value) in labels {
            *keys.entry(key).or_default().entry(value).or_default() += 1;
        }
    }
    keys.into_iter()
        .filter(|(key, values)| {
            point_keys.contains(*key)
                || values.len() > 1
                || values.values().sum::<u64>() < series.len() as u64
        })
        .map(|(key, values)| {
            let mut values: Vec<(String, u64)> = values
                .into_iter()
                .map(|(v, n)| (v.to_string(), n))
                .collect();
            values.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let series = values.iter().map(|(_, n)| n).sum();
            let distinct = values.len() as u64;
            sample(&mut values);
            SeriesAttribute {
                key: key.to_string(),
                series,
                values,
                distinct,
            }
        })
        .collect()
}

/// The one of `names`; empty for none or several.
fn only(names: &BTreeSet<String>) -> String {
    match names.len() {
        1 => names.first().cloned().unwrap_or_default(),
        _ => String::new(),
    }
}

/// The labels a series of `metric`'s with the point `attributes` is told
/// apart by by default: [`SERVICE_NAME`], [`SCOPE_NAME`] and `attributes`,
/// which win over them; sorted by key.
fn identity(metric: &MetricDescriptor, attributes: &[(String, String)]) -> Vec<(String, String)> {
    let mut labels: BTreeMap<String, String> = attributes.iter().cloned().collect();
    for (key, value) in [(SERVICE_NAME, &metric.service), (SCOPE_NAME, &metric.scope)] {
        if !value.is_empty() {
            labels
                .entry(key.to_string())
                .or_insert_with(|| value.clone());
        }
    }
    labels.into_iter().collect()
}

/// `identity` but for [`SERVICE_NAME`] where `metric` is folded across
/// services by default.
fn default_labels(
    mut identity: Vec<(String, String)>,
    metric: &MetricDescriptor,
    app_wide: &BTreeSet<String>,
) -> Vec<(String, String)> {
    if metric.across_services(app_wide) {
        identity.retain(|(key, _)| key != SERVICE_NAME);
    }
    identity
}

/// The labels of a stream's resource and scope, encoded as stored: the
/// resource's attributes, and the scope's name and version as
/// [`SCOPE_NAME`] and [`SCOPE_VERSION`].
fn stream_labels(
    resource: &[u8],
    scope: &[u8],
) -> Result<BTreeMap<String, String>, TraceStoreError> {
    let mut labels = BTreeMap::new();
    let resource = ResourceMetrics::decode(resource)?;
    for kv in resource.resource.iter().flat_map(|r| &r.attributes) {
        labels.insert(
            kv.key.clone(),
            kv.value.as_ref().map(text).unwrap_or_default(),
        );
    }
    if let Some(scope) = ScopeMetrics::decode(scope)?.scope {
        for (key, value) in [(SCOPE_NAME, scope.name), (SCOPE_VERSION, scope.version)] {
            if !value.is_empty() {
                labels.insert(key.to_string(), value);
            }
        }
    }
    Ok(labels)
}

/// The streams stored of the metric `name`, or of every metric, with each
/// of the `wanted` labels, with their points from `since` on, oldest first;
/// ordered by metric, then labels. A checkout's points are a stream apart
/// from another's of the same labels.
fn read_streams(
    conn: &encore_migrate::rusqlite::Connection,
    name: Option<&str>,
    workspace: Option<&str>,
    wanted: &[(String, String)],
    since: u64,
) -> Result<Vec<Stream>, TraceStoreError> {
    // Keep the equality visible to SQLite so a named query uses metrics_name.
    let by_name = if name.is_some() {
        "m.name = ?1 AND"
    } else {
        ""
    };
    let filter = format!("{by_name} (?2 IS NULL OR m.workspace = ?2)");
    // When few points have arrived, discovering active series by time is
    // cheaper than probing each historical label set. Compare recent points
    // with matching series, stopping as soon as either cursor runs out.
    let sparse = {
        let mut recent = conn.prepare("SELECT 1 FROM metric_points WHERE time_unix_nanos >= ?1")?;
        let mut points = recent.query([since as i64])?;
        if points.next()?.is_none() {
            return Ok(Vec::new());
        }
        let mut stored = conn.prepare(&format!(
            "SELECT 1 FROM metrics m JOIN metric_series s ON m.id = s.metric_id WHERE {filter}"
        ))?;
        let mut sets = stored.query(params![name, workspace])?;
        loop {
            if sets.next()?.is_none() {
                break false;
            }
            if points.next()?.is_none() {
                break true;
            }
        }
    };
    let series = if sparse {
        "(SELECT DISTINCT metric_id, attributes FROM metric_points INDEXED BY metric_points_time
          WHERE time_unix_nanos >= ?3)"
    } else {
        "(SELECT s.metric_id, s.attributes FROM metric_series s
          WHERE EXISTS (SELECT 1 FROM metric_points p WHERE p.metric_id = s.metric_id
                        AND p.attributes = s.attributes AND p.time_unix_nanos >= ?3))"
    };
    let mut metrics = conn.prepare(&format!(
        "SELECT m.service_name, m.scope_name, m.name, m.kind, m.temporality, m.monotonic,
                m.unit, m.description, m.id, m.resource, m.scope, m.workspace, s.attributes
         FROM metrics m JOIN {series} s ON s.metric_id = m.id WHERE {filter}"
    ))?;

    // A description change can split a stream across several stored metrics.
    // Group by the resource and scope labels, raw point attributes
    // and checkout, keeping descriptions out of the key.
    type StreamKey = (MetricDescriptor, BTreeMap<String, String>, Vec<u8>, String);
    struct Source {
        id: i64,
        kind: Option<MetricKind>,
        description: String,
    }
    let mut streams: BTreeMap<StreamKey, Vec<Source>> = BTreeMap::new();
    let mut rows = metrics.query(params![name, workspace, since as i64])?;
    while let Some(row) = rows.next()? {
        let mut metric = descriptor(row, 0)?;
        let description = std::mem::take(&mut metric.description);
        let kind = MetricKind::from_i64(row.get(3)?);
        let id: i64 = row.get(8)?;
        let base = stream_labels(&row.get::<_, Vec<u8>>(9)?, &row.get::<_, Vec<u8>>(10)?)?;
        let checkout: String = row.get(11)?;
        let key = (metric, base, row.get(12)?, checkout);
        streams.entry(key).or_default().push(Source {
            id,
            kind,
            description,
        });
    }

    // With both leading keys of metric_points_series fixed, SQLite can seek
    // to the start of the lookback and read in time and insertion order.
    let mut points = conn.prepare(
        "SELECT p.id, p.start_unix_nanos, p.time_unix_nanos, p.value, p.count, p.sum, p.min,
                p.max, p.point, e.time_unix_nanos, e.value, e.trace_id, e.span_id
         FROM metric_points p LEFT JOIN metric_exemplars e ON e.point_id = p.id
         WHERE p.metric_id = ?1 AND p.attributes = ?2 AND p.time_unix_nanos >= ?3
         ORDER BY p.time_unix_nanos, p.id",
    )?;
    let mut out = Vec::new();
    for ((mut metric, mut labels, raw, _), sources) in streams {
        let attributes = attribute_text(&raw)?;
        labels.extend(attributes.iter().cloned());
        let labels: Vec<_> = labels.into_iter().collect();
        if !wanted.iter().all(|w| labels.contains(w)) {
            continue;
        }

        // Several exemplars of one point give several adjacent rows.
        let mut samples: Vec<(i64, &str, PointRow)> = Vec::new();
        for source in &sources {
            let mut rows = points.query(params![source.id, raw, since as i64])?;
            while let Some(row) = rows.next()? {
                let id: i64 = row.get(0)?;
                if samples.last().is_none_or(|(prev, ..)| *prev != id) {
                    let p = stored_point(row, 2, source.kind)?;
                    samples.push((
                        id,
                        &source.description,
                        PointRow {
                            start_unix_nanos: row.get::<_, i64>(1)? as u64,
                            time_unix_nanos: p.time,
                            value: p.value()?,
                            exemplars: Vec::new(),
                        },
                    ));
                }
                if let Some(time) = row.get::<_, Option<i64>>(9)? {
                    let (_, _, point) = samples.last_mut().expect("point just read");
                    point.exemplars.push(ExemplarRow {
                        time_unix_nanos: time as u64,
                        value: row.get(10)?,
                        trace_id: row.get(11)?,
                        span_id: row.get(12)?,
                    });
                }
            }
        }

        // Restore the original order across sources. The last point supplies
        // the description, even when the most recent export arrived late.
        if sources.len() > 1 {
            samples.sort_unstable_by_key(|(id, _, p)| (p.time_unix_nanos, *id));
        }
        let Some((_, description, _)) = samples.last() else {
            continue;
        };
        metric.description = (*description).to_owned();
        let points = samples
            .into_iter()
            .map(|(_, _, mut p)| {
                p.exemplars.sort_by_key(|e| e.time_unix_nanos);
                p
            })
            .collect();
        out.push(Stream {
            identity: identity(&metric, &attributes),
            metric,
            labels,
            points,
        });
    }
    Ok(out)
}

/// What series are folded together by: the metric and the labels kept.
type GroupKey = (MetricDescriptor, Vec<(String, String)>);

/// `streams` as [`TraceStore::get_metric`] returns them: folded together but
/// for the label keys in `group_by`, or without, but for their default labels
/// (see [`default_labels`]). Each with its stats over `window`, and its
/// points in it if `points`.
///
/// A cumulative metric's points of each start are a stream of their own.
/// Each stream's stats are its own, then added up: a counter's increases
/// and a histogram's measurements, whether its streams record at once, as
/// a run's gateways, or one after another, as a process's before and after
/// it restarts. A gauge's and an up-down counter's are of its streams'
/// values added up while they hold (see [`merge_points`]): streams alike in
/// their identity and the labels grouped by are a lineage, where a stream
/// begun after another's last point, as a restarted process's, supersedes
/// it.
fn group_series(
    streams: impl IntoIterator<Item = Stream>,
    app_wide: &BTreeSet<String>,
    group_by: Option<&[String]>,
    window: &Window,
    points: bool,
) -> Vec<SeriesRow> {
    let mut services: BTreeMap<MetricDescriptor, BTreeSet<String>> = BTreeMap::new();
    let mut scopes: BTreeMap<MetricDescriptor, BTreeSet<String>> = BTreeMap::new();
    let mut merged: BTreeSet<MetricDescriptor> = BTreeSet::new();
    // Each group's lineages, by their identity and the labels grouped by:
    // a description, and the streams.
    type Lineages = BTreeMap<Vec<(String, String)>, (String, Vec<Vec<PointRow>>)>;
    let mut grouped: BTreeMap<GroupKey, Lineages> = BTreeMap::new();
    for s in streams {
        let key = listed_key(&s.metric);
        let (labels, series) = match group_by {
            None => (
                default_labels(s.identity.clone(), &s.metric, app_wide),
                s.identity,
            ),
            Some(keys) => {
                let kept = |extra: &[(String, String)]| -> Vec<(String, String)> {
                    s.labels
                        .iter()
                        .filter(|(k, _)| keys.contains(k) || extra.iter().any(|(e, _)| e == k))
                        .cloned()
                        .collect()
                };
                (kept(&[]), kept(&s.identity))
            }
        };
        if s.metric.merged(app_wide) {
            merged.insert(key.clone());
        }
        if !s.metric.service.is_empty() {
            services
                .entry(key.clone())
                .or_default()
                .insert(s.metric.service.clone());
        }
        scopes
            .entry(key.clone())
            .or_default()
            .insert(s.metric.scope.clone());
        let cumulative = s.metric.temporality == CUMULATIVE;
        let (description, lineage) = grouped
            .entry((key, labels))
            .or_default()
            .entry(series)
            .or_default();
        if description.is_empty() {
            *description = s.metric.description;
        }
        lineage.extend(by_start(s.points, cumulative));
    }
    let mut rows: Vec<SeriesRow> = grouped
        .into_iter()
        .map(|((key, labels), group)| {
            let description = group
                .values()
                .map(|(d, _)| d)
                .find(|d| !d.is_empty())
                .cloned()
                .unwrap_or_default();
            let lineages: Vec<Vec<Vec<PointRow>>> =
                group.into_values().map(|(_, streams)| streams).collect();
            let cumulative = key.temporality == CUMULATIVE;
            let mut stats = WindowStats::default();
            if key.adds() {
                for s in lineages.iter().flatten() {
                    stats.add(additive_stats(s, cumulative, window));
                }
            }
            let joined = if !key.adds() || points {
                // A gauge's values hold until the next.
                merge_points(lineages, cumulative || key.kind == MetricKind::Gauge)
            } else {
                Vec::new()
            };
            if !key.adds() {
                stats = level_stats(&joined, window);
            }
            let key_services = services.get(&key).cloned().unwrap_or_default();
            let key_scopes = scopes.get(&key).cloned().unwrap_or_default();
            SeriesRow {
                metric: MetricDescriptor {
                    description,
                    service: if merged.contains(&key) {
                        String::new()
                    } else {
                        only(&key_services)
                    },
                    scope: only(&key_scopes),
                    ..key
                },
                services: key_services.into_iter().collect(),
                scopes: key_scopes.into_iter().collect(),
                labels,
                stats,
                points: if points {
                    joined
                        .into_iter()
                        .filter(|p| window.contains(p.time_unix_nanos))
                        .collect()
                } else {
                    Vec::new()
                },
            }
        })
        .collect();
    // Stable: ties keep their labels' order.
    rows.sort_by(|a, b| {
        a.metric.cmp(&b.metric).then(
            b.stats
                .activity()
                .partial_cmp(&a.stats.activity())
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    rows
}

/// `p`'s value, if it has one and it is not a number other than finite.
fn finite_value(p: &PointRow) -> Option<&PointValue> {
    p.value
        .as_ref()
        .filter(|v| !matches!(v, PointValue::Number(n) if !n.is_finite()))
}

/// The stats over `window` of a counter's, histogram's or summary's
/// `points`, one series' oldest first: what each point in the window added
/// since the one before, a point after a reset (a new start, or less) all it
/// holds, and the first all it holds if it started in the window. Points
/// with no value or a non-finite one are left out.
fn additive_stats(points: &[PointRow], cumulative: bool, window: &Window) -> WindowStats {
    let mut stats = WindowStats {
        trend: vec![0.0; window.buckets as usize],
        ..Default::default()
    };
    let mut prev: Option<&PointRow> = None;
    for p in points {
        let Some(value) = finite_value(p) else {
            continue;
        };
        if window.contains(p.time_unix_nanos) {
            let added = match prev {
                _ if !cumulative => Some(value.clone()),
                Some(prev) if prev.start_unix_nanos == p.start_unix_nanos => finite_value(prev)
                    .and_then(|before| since(value, before))
                    .or_else(|| Some(value.clone())),
                Some(_) => Some(value.clone()),
                None if p.start_unix_nanos >= window.from_unix_nanos => Some(value.clone()),
                None => None,
            };
            let count = match added {
                Some(PointValue::Number(n)) => {
                    stats.increase = Some(stats.increase.unwrap_or(0.0) + n);
                    n
                }
                Some(PointValue::Distribution(d)) => {
                    let count = d.count as f64;
                    stats.distribution = Some(match stats.distribution.take() {
                        Some(mut acc) => {
                            acc.merge(&d);
                            acc
                        }
                        None => d,
                    });
                    count
                }
                None => 0.0,
            };
            if let Some(b) = window.bucket(p.time_unix_nanos) {
                stats.trend[b] += count;
            }
            for e in p.exemplars.iter().filter(|e| e.trace_id.is_some()) {
                stats.exemplar = greatest(stats.exemplar.take(), Some(e.clone()));
            }
        }
        prev = Some(p);
    }
    if stats.increase.is_none() && stats.distribution.is_none() {
        // Points in the window with none before to measure from: it added
        // nothing. No points in the window: no stats.
        match points
            .iter()
            .filter(|p| window.contains(p.time_unix_nanos))
            .find_map(finite_value)
        {
            Some(PointValue::Number(_)) => stats.increase = Some(0.0),
            Some(PointValue::Distribution(_)) => stats.distribution = Some(Distribution::default()),
            None => {}
        }
    }
    stats
}

/// What `later` added since `earlier`, points of one series; `None` if it
/// holds less, as after a reset.
fn since(later: &PointValue, earlier: &PointValue) -> Option<PointValue> {
    match (later, earlier) {
        (PointValue::Number(a), PointValue::Number(b)) => {
            (a >= b).then(|| PointValue::Number(a - b))
        }
        (PointValue::Distribution(a), PointValue::Distribution(b)) => {
            a.since(b).map(PointValue::Distribution)
        }
        _ => None,
    }
}

/// The stats over `window` of a gauge's or up-down counter's `points`,
/// oldest first: its finite values in the window.
fn level_stats(points: &[PointRow], window: &Window) -> WindowStats {
    let mut stats = WindowStats {
        trend: vec![f64::NAN; window.buckets as usize],
        ..Default::default()
    };
    for p in points.iter().filter(|p| window.contains(p.time_unix_nanos)) {
        let Some(&PointValue::Number(n)) = finite_value(p) else {
            continue;
        };
        stats.last = Some(n);
        stats.min = min_of(stats.min, Some(n), f64::min);
        stats.max = min_of(stats.max, Some(n), f64::max);
        if let Some(b) = window.bucket(p.time_unix_nanos) {
            stats.trend[b] = n;
        }
    }
    for b in 1..stats.trend.len() {
        if stats.trend[b].is_nan() {
            stats.trend[b] = stats.trend[b - 1];
        }
    }
    stats
}

/// OTLP's cumulative `AggregationTemporality`.
const CUMULATIVE: i32 = 2;

/// `points`, of one stored stream oldest first, as the streams they are: a
/// cumulative metric's of each start a stream of its own, by start.
fn by_start(points: Vec<PointRow>, cumulative: bool) -> Vec<Vec<PointRow>> {
    if !cumulative {
        return vec![points];
    }
    let mut streams: BTreeMap<u64, Vec<PointRow>> = BTreeMap::new();
    for p in points {
        streams.entry(p.start_unix_nanos).or_default().push(p);
    }
    streams.into_values().collect()
}

/// How much newer than a stream's last point a point of its lineage is for
/// the stream's value to no longer hold: more than an export interval.
const STALE_NANOS: u64 = LOOK_BACK_NANOS;

/// When `stream` began: its start, if it has one no later than its first
/// point, else its first point.
fn begin(stream: &[PointRow]) -> u64 {
    let Some(first) = stream.first() else {
        return 0;
    };
    match first.start_unix_nanos {
        0 => first.time_unix_nanos,
        start => start.min(first.time_unix_nanos),
    }
}

/// The points of `lineages`' streams, each oldest first, of one metric, as
/// one series: at each time any has a point, the values of the points at
/// that time added up, and, when values are `held` (a cumulative metric's,
/// a gauge's), those of each other stream's latest point before it, while
/// it holds. A stream's value holds until a stream of its lineage that began
/// after its last point has a point, as a restarted process's, or one of its
/// lineage's points is over [`STALE_NANOS`] newer than its last, as when one
/// of several stops. A merged point starts at the latest start of those it
/// adds up.
fn merge_points(lineages: Vec<Vec<Vec<PointRow>>>, held: bool) -> Vec<PointRow> {
    let streams: Vec<(usize, Vec<PointRow>)> = lineages
        .into_iter()
        .enumerate()
        .flat_map(|(l, streams)| streams.into_iter().map(move |s| (l, s)))
        .filter(|(_, s)| !s.is_empty())
        .collect();
    if streams.len() == 1 {
        return streams
            .into_iter()
            .next()
            .map(|(_, s)| s)
            .unwrap_or_default();
    }
    let last = |s: &[PointRow]| s.last().map_or(0, |p| p.time_unix_nanos);
    // When each stream is superseded: the first point of the first stream of
    // its lineage begun after its last.
    let superseded: Vec<Option<u64>> = streams
        .iter()
        .map(|(l, s)| {
            streams
                .iter()
                .filter(|(m, r)| m == l && begin(r) > last(s))
                .filter_map(|(_, r)| r.first().map(|p| p.time_unix_nanos))
                .min()
        })
        .collect();
    let mut times: Vec<u64> = streams
        .iter()
        .flat_map(|(_, s)| s.iter().map(|p| p.time_unix_nanos))
        .collect();
    times.sort_unstable();
    times.dedup();
    let mut next = vec![0; streams.len()];
    let mut latest: Vec<Option<&PointRow>> = vec![None; streams.len()];
    // Each lineage's newest point so far.
    let mut newest: BTreeMap<usize, u64> = BTreeMap::new();
    let mut merged = Vec::with_capacity(times.len());
    for time in times {
        let mut point = PointRow {
            start_unix_nanos: 0,
            time_unix_nanos: time,
            value: None,
            exemplars: Vec::new(),
        };
        let mut adding: Vec<&PointRow> = Vec::new();
        for (i, (l, s)) in streams.iter().enumerate() {
            while let Some(p) = s.get(next[i]).filter(|p| p.time_unix_nanos <= time) {
                next[i] += 1;
                latest[i] = Some(p);
                newest.insert(
                    *l,
                    p.time_unix_nanos.max(newest.get(l).copied().unwrap_or(0)),
                );
                if p.time_unix_nanos == time {
                    point.exemplars.extend(p.exemplars.iter().cloned());
                    if !held {
                        adding.push(p);
                    }
                }
            }
        }
        if held {
            for (i, (l, s)) in streams.iter().enumerate() {
                let holds = superseded[i].is_none_or(|at| at > time)
                    && last(s).saturating_add(STALE_NANOS) >= newest.get(l).copied().unwrap_or(0);
                if holds {
                    adding.extend(latest[i]);
                }
            }
        }
        for p in adding {
            point.start_unix_nanos = point.start_unix_nanos.max(p.start_unix_nanos);
            point.value = match (point.value.take(), p.value.clone()) {
                (Some(acc), Some(value)) => Some(add(acc, value)),
                (acc, value) => acc.or(value),
            };
        }
        merged.push(point);
    }
    merged
}

/// `a` and `b` added up: numbers summed, distributions merged; of
/// different shapes, `a`.
fn add(a: PointValue, b: PointValue) -> PointValue {
    match (a, b) {
        (PointValue::Number(a), PointValue::Number(b)) => PointValue::Number(a + b),
        (PointValue::Distribution(mut a), PointValue::Distribution(b)) => {
            a.merge(&b);
            PointValue::Distribution(a)
        }
        (a, _) => a,
    }
}

/// A [`MetricDescriptor`] read from columns from `at` on: service, scope,
/// name, kind, temporality, monotonic, unit, description.
fn descriptor(row: &Row<'_>, at: usize) -> encore_migrate::rusqlite::Result<MetricDescriptor> {
    let kind: i64 = row.get(at + 3)?;
    Ok(MetricDescriptor {
        service: row.get(at)?,
        scope: row.get(at + 1)?,
        name: row.get(at + 2)?,
        kind: MetricKind::from_i64(kind).unwrap_or(MetricKind::Gauge),
        temporality: row.get(at + 4)?,
        monotonic: row.get::<_, i64>(at + 5)? != 0,
        unit: row.get(at + 6)?,
        description: row.get(at + 7)?,
    })
}

/// A point's columns as stored, to make a [`PointValue`] of.
struct StoredPoint {
    kind: Option<MetricKind>,
    time: u64,
    value: Option<f64>,
    count: Option<i64>,
    sum: Option<f64>,
    min: Option<f64>,
    max: Option<f64>,
    point: Vec<u8>,
}

/// A [`StoredPoint`] read from columns from `at` on: time, value, count, sum,
/// min, max, point.
fn stored_point(
    row: &Row<'_>,
    at: usize,
    kind: Option<MetricKind>,
) -> encore_migrate::rusqlite::Result<StoredPoint> {
    Ok(StoredPoint {
        kind,
        time: row.get::<_, i64>(at)? as u64,
        value: row.get(at + 1)?,
        count: row.get(at + 2)?,
        sum: row.get(at + 3)?,
        min: row.get(at + 4)?,
        max: row.get(at + 5)?,
        point: row.get(at + 6)?,
    })
}

impl StoredPoint {
    fn value(&self) -> Result<Option<PointValue>, TraceStoreError> {
        let Some(kind) = self.kind else {
            return Ok(None);
        };
        let mut dist = Distribution {
            count: self.count.unwrap_or(0) as u64,
            sum: self.sum,
            min: self.min,
            max: self.max,
            ..Default::default()
        };
        match kind {
            MetricKind::Gauge | MetricKind::Sum => return Ok(self.value.map(PointValue::Number)),
            MetricKind::Histogram => {
                let p = HistogramDataPoint::decode(self.point.as_slice())?;
                if buckets_fit(&p) {
                    let bounds = &p.explicit_bounds;
                    dist.buckets = p
                        .bucket_counts
                        .iter()
                        .enumerate()
                        .map(|(i, count)| Bucket {
                            lower: i
                                .checked_sub(1)
                                .and_then(|i| bounds.get(i).copied())
                                .unwrap_or(f64::NEG_INFINITY),
                            upper: bounds.get(i).copied().unwrap_or(f64::INFINITY),
                            count: *count,
                        })
                        .collect();
                }
            }
            MetricKind::ExponentialHistogram => {
                let p = ExponentialHistogramDataPoint::decode(self.point.as_slice())?;
                let exponential = Exponential::of(&p);
                dist.buckets = exponential.buckets();
                dist.exponential = Some(exponential);
            }
            MetricKind::Summary => {
                let p = SummaryDataPoint::decode(self.point.as_slice())?;
                dist.quantiles = p
                    .quantile_values
                    .iter()
                    .map(|q| (q.quantile, q.value))
                    .collect();
            }
        }
        Ok(Some(PointValue::Distribution(dist)))
    }
}

/// Canonical encoded attributes as `(key, value)` text pairs.
fn attribute_text(encoded: &[u8]) -> Result<Vec<(String, String)>, TraceStoreError> {
    Ok(super::attribute_text(
        &KeyValueList::decode(encoded)?.values,
    ))
}

/// An attribute value as text: a string as it is, anything else as JSON
/// would write it.
pub(super) fn text(value: &AnyValue) -> String {
    match &value.value {
        Some(any_value::Value::StringValue(s)) => s.clone(),
        _ => json(value).to_string(),
    }
}

/// An attribute value as JSON, bytes as hex.
pub(crate) fn json(value: &AnyValue) -> serde_json::Value {
    use any_value::Value;
    match &value.value {
        None => serde_json::Value::Null,
        Some(Value::StringValue(s)) => s.clone().into(),
        Some(Value::BoolValue(b)) => (*b).into(),
        Some(Value::IntValue(i)) => (*i).into(),
        Some(Value::DoubleValue(d)) => (*d).into(),
        Some(Value::BytesValue(b)) => b
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
            .into(),
        Some(Value::ArrayValue(a)) => a.values.iter().map(json).collect(),
        Some(Value::KvlistValue(kv)) => kv
            .values
            .iter()
            .map(|kv| {
                let value = kv.value.as_ref().map(json).unwrap_or_default();
                (kv.key.clone(), value)
            })
            .collect::<serde_json::Map<_, _>>()
            .into(),
    }
}

fn insert_resource_metrics(
    tx: &Transaction<'_>,
    workspace: &str,
    rm: &ResourceMetrics,
) -> Result<(), TraceStoreError> {
    let resource = ResourceMetrics {
        resource: rm.resource.clone(),
        scope_metrics: Vec::new(),
        schema_url: rm.schema_url.clone(),
    }
    .encode_to_vec();
    let service = rm
        .resource
        .iter()
        .flat_map(|r| &r.attributes)
        .find(|kv| kv.key == "service.name")
        .and_then(|kv| kv.value.as_ref())
        .map(text)
        .unwrap_or_default();
    for sm in &rm.scope_metrics {
        let scope = ScopeMetrics {
            scope: sm.scope.clone(),
            metrics: Vec::new(),
            schema_url: sm.schema_url.clone(),
        }
        .encode_to_vec();
        let scope_name = sm.scope.as_ref().map_or("", |s| s.name.as_str());
        for metric in &sm.metrics {
            let Some((kind, temporality, monotonic, points)) = data(metric) else {
                continue;
            };
            tx.execute(
                "INSERT INTO metrics (workspace, resource, scope, service_name, scope_name, name,
                                      description, unit, kind, temporality, monotonic)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT DO NOTHING",
                params![
                    workspace,
                    resource,
                    scope,
                    service,
                    scope_name,
                    metric.name,
                    metric.description,
                    metric.unit,
                    kind as i64,
                    temporality,
                    monotonic,
                ],
            )?;
            let metric_id: i64 = tx.query_row(
                "SELECT id FROM metrics
                 WHERE workspace = ?1 AND resource = ?2 AND scope = ?3 AND name = ?4
                       AND description = ?5 AND unit = ?6 AND kind = ?7
                       AND temporality = ?8 AND monotonic = ?9",
                params![
                    workspace,
                    resource,
                    scope,
                    metric.name,
                    metric.description,
                    metric.unit,
                    kind as i64,
                    temporality,
                    monotonic,
                ],
                |row| row.get(0),
            )?;
            for point in points {
                insert_point(tx, metric_id, point)?;
            }
        }
    }
    Ok(())
}

fn insert_point(tx: &Transaction<'_>, metric_id: i64, p: NewPoint) -> Result<(), TraceStoreError> {
    let mut stmt = tx.prepare_cached(
        "INSERT INTO metric_points (metric_id, attributes, start_unix_nanos, time_unix_nanos,
                                    value, count, sum, min, max, point)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
    )?;
    stmt.execute(params![
        metric_id,
        p.attributes,
        p.start as i64,
        p.time as i64,
        p.value,
        p.count.map(|c| c as i64),
        p.sum,
        p.min,
        p.max,
        p.point,
    ])?;
    let point_id = tx.last_insert_rowid();
    tx.prepare_cached(
        "INSERT INTO metric_series (metric_id, attributes) VALUES (?1, ?2)
         ON CONFLICT DO NOTHING",
    )?
    .execute(params![metric_id, p.attributes])?;
    let mut stmt = tx.prepare_cached(
        "INSERT INTO metric_exemplars (point_id, time_unix_nanos, value, trace_id, span_id)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for e in &p.exemplars {
        let value = match e.value {
            Some(exemplar::Value::AsDouble(v)) => Some(v),
            Some(exemplar::Value::AsInt(v)) => Some(v as f64),
            None => None,
        };
        stmt.execute(params![
            point_id,
            e.time_unix_nano as i64,
            value,
            (!e.trace_id.is_empty()).then_some(&e.trace_id),
            (!e.span_id.is_empty()).then_some(&e.span_id),
        ])?;
    }
    Ok(())
}

/// Deletes the metrics no series is left of.
fn delete_unused_metrics(tx: &Transaction<'_>) -> Result<(), TraceStoreError> {
    tx.execute(
        "DELETE FROM metrics WHERE id NOT IN (SELECT metric_id FROM metric_series)",
        [],
    )?;
    Ok(())
}

/// The local OTLP receiver's metrics sink: what runtimes export to it goes into a
/// [`TraceStore`], as the checkout's whose session it is.
pub struct MetricStoreSink {
    store: TraceStore,
    workspace: String,
}

impl MetricStoreSink {
    pub fn new(store: TraceStore, workspace: impl Into<String>) -> Arc<Self> {
        Arc::new(MetricStoreSink {
            store,
            workspace: workspace.into(),
        })
    }

    pub(crate) async fn export(&self, request: ExportMetricsServiceRequest) -> Result<(), String> {
        let (store, workspace) = (self.store.clone(), self.workspace.clone());
        tokio::task::spawn_blocking(move || store.insert_metrics(&workspace, &request))
            .await
            .map_err(|err| err.to_string())?
            .map_err(|err| format!("store metrics: {err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_telemetry::otlp::common::v1::InstrumentationScope;
    use encore_telemetry::otlp::metrics::v1::{
        AggregationTemporality, ExponentialHistogram, Gauge, Histogram, Sum,
        exponential_histogram_data_point::Buckets,
    };
    use encore_telemetry::otlp::resource::v1::Resource;

    const S: u64 = 1_000_000_000;

    fn kv(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.into())),
            }),
        }
    }

    fn export(service: &str, metrics: Vec<Metric>) -> ExportMetricsServiceRequest {
        export_in(service, "shop", metrics)
    }

    fn export_in(service: &str, scope: &str, metrics: Vec<Metric>) -> ExportMetricsServiceRequest {
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: vec![kv("service.name", service)],
                    ..Default::default()
                }),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(InstrumentationScope {
                        name: scope.into(),
                        ..Default::default()
                    }),
                    metrics,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    fn counter(points: Vec<NumberDataPoint>) -> Metric {
        Metric {
            name: "orders".into(),
            unit: "{order}".into(),
            description: "Orders placed.".into(),
            data: Some(metric::Data::Sum(Sum {
                data_points: points,
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                is_monotonic: true,
            })),
            ..Default::default()
        }
    }

    fn count(attrs: &[(&str, &str)], start: u64, time: u64, value: i64) -> NumberDataPoint {
        NumberDataPoint {
            attributes: attrs.iter().map(|(k, v)| kv(k, v)).collect(),
            start_time_unix_nano: start,
            time_unix_nano: time,
            value: Some(number_data_point::Value::AsInt(value)),
            ..Default::default()
        }
    }

    fn histogram(time: u64, counts: Vec<u64>, trace: Option<u8>) -> Metric {
        Metric {
            name: "latency".into(),
            unit: "s".into(),
            data: Some(metric::Data::Histogram(Histogram {
                data_points: vec![HistogramDataPoint {
                    start_time_unix_nano: 1,
                    time_unix_nano: time,
                    count: counts.iter().sum(),
                    sum: Some(1.0),
                    bucket_counts: counts,
                    explicit_bounds: vec![0.1, 0.5, 1.0],
                    min: Some(0.05),
                    max: Some(2.0),
                    exemplars: trace
                        .map(|t| Exemplar {
                            time_unix_nano: time,
                            value: Some(exemplar::Value::AsDouble(0.3)),
                            trace_id: vec![t; 16],
                            span_id: vec![t; 8],
                            ..Default::default()
                        })
                        .into_iter()
                        .collect(),
                    ..Default::default()
                }],
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
            })),
            ..Default::default()
        }
    }

    /// `series`' labels as `key=value`, space-separated.
    fn labels(series: &SeriesRow) -> String {
        let labels: Vec<_> = series
            .labels
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        labels.join(" ")
    }

    /// `series`' label `key`; empty for none.
    fn label<'a>(series: &'a SeriesRow, key: &str) -> &'a str {
        series
            .labels
            .iter()
            .find(|(k, _)| k == key)
            .map_or("", |(_, v)| v.as_str())
    }

    fn pair(key: &str, value: &str) -> (String, String) {
        (key.to_string(), value.to_string())
    }

    fn numbers(series: &SeriesRow) -> Vec<f64> {
        series
            .points
            .iter()
            .map(|p| match p.value {
                Some(PointValue::Number(n)) => n,
                ref other => panic!("not a number: {other:?}"),
            })
            .collect()
    }

    /// The shared and global metrics of the app the tests' metrics are of.
    fn app_wide() -> BTreeSet<String> {
        ["latency", "orders", "queue"].map(String::from).into()
    }

    /// The last hour: every point kept.
    fn hour() -> Window {
        Window::last(KEEP_NANOS, 0)
    }

    fn query(name: &str) -> MetricQuery {
        MetricQuery {
            name: name.into(),
            app_wide: app_wide(),
            window: hour(),
            points: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn metrics_are_listed_with_their_stats() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let paid = [("status", "paid")];
        let open = [("status", "open")];
        for (i, (paid_n, open_n)) in [(1, 2), (4, 3)].into_iter().enumerate() {
            let t = now - S * (10 - i as u64);
            store
                .insert_metrics(
                    "default",
                    &export(
                        "orders",
                        vec![
                            counter(vec![count(&paid, 1, t, paid_n), count(&open, 1, t, open_n)]),
                            histogram(t, vec![1, 2, 1, 0], None),
                        ],
                    ),
                )
                .unwrap();
        }
        let gauge = Metric {
            name: "queue".into(),
            data: Some(metric::Data::Gauge(Gauge {
                data_points: vec![NumberDataPoint {
                    time_unix_nano: now,
                    value: Some(number_data_point::Value::AsDouble(7.5)),
                    ..Default::default()
                }],
            })),
            ..Default::default()
        };
        store
            .insert_metrics("default", &export("billing", vec![gauge]))
            .unwrap();

        let listed = store
            .list_metrics(Some("default"), &BTreeSet::new(), &hour())
            .unwrap();
        let names: Vec<_> = listed
            .iter()
            .map(|m| (m.metric.service.as_str(), m.metric.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("orders", "latency"),
                ("orders", "orders"),
                ("billing", "queue")
            ]
        );
        assert_eq!(listed[2].stats.last, Some(7.5));
        assert_eq!(listed[2].metric.kind, MetricKind::Gauge);
        assert_eq!(listed[2].services, ["billing"]);

        let orders = &listed[1];
        assert_eq!(
            orders.metric,
            MetricDescriptor {
                service: "orders".into(),
                scope: "shop".into(),
                name: "orders".into(),
                kind: MetricKind::Sum,
                temporality: AggregationTemporality::Cumulative as i32,
                monotonic: true,
                unit: "{order}".into(),
                description: "Orders placed.".into(),
            }
        );
        assert_eq!(orders.series_count, 2);
        // Told apart by status; their one service and scope tell none apart.
        assert_eq!(
            orders.attributes,
            [SeriesAttribute {
                key: "status".into(),
                series: 2,
                values: vec![("open".into(), 1), ("paid".into(), 1)],
                distinct: 2,
            }]
        );
        assert!(listed[2].attributes.is_empty());
        // Both series' increases since their first points, added up.
        assert_eq!(orders.stats.increase, Some(4.0));

        // Its first point is all it has: nothing measured since.
        let latency = listed[0].stats.distribution.as_ref().unwrap();
        assert_eq!(latency.count, 0);

        // Another checkout's are not this one's.
        assert!(
            store
                .list_metrics(Some("feature"), &BTreeSet::new(), &hour())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store
                .list_metrics(None, &BTreeSet::new(), &hour())
                .unwrap()
                .len(),
            3
        );
        // A metric with no point in the window is listed, without stats.
        let later = Window {
            from_unix_nanos: now,
            to_unix_nanos: now + S,
            buckets: 0,
        };
        let listed = store.list_metrics(None, &BTreeSet::new(), &later).unwrap();
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[2].stats, WindowStats::default());
    }

    #[test]
    fn a_metrics_series_attributes_are_its_points_and_those_telling_them_apart() {
        let series: BTreeSet<Vec<(String, String)>> = (0..12)
            .map(|i| {
                let mut labels = vec![
                    pair("region", "eu"),
                    pair(SERVICE_NAME, "orders"),
                    pair("shard", &format!("s{:02}", i % 11)),
                    pair("zone", &format!("z{}", i % 10)),
                ];
                if i == 0 {
                    labels.push(pair("tenant", "acme"));
                }
                labels
            })
            .collect();
        let points = ["region", "shard", "tenant", "zone"]
            .map(String::from)
            .into();
        let attributes = series_attributes(&series, &points);
        let keys: Vec<_> = attributes.iter().map(|a| a.key.as_str()).collect();
        // `region` is every series' one value, but a point attribute; their
        // one service tells none apart.
        assert_eq!(keys, ["region", "shard", "tenant", "zone"]);
        assert_eq!(attributes[0].values, [("eu".to_string(), 12)]);
        // More than ten values: the five most carried.
        let shard = &attributes[1];
        assert_eq!((shard.series, shard.distinct), (12, 11));
        assert_eq!(
            shard.values,
            [("s00", 2), ("s01", 1), ("s02", 1), ("s03", 1), ("s04", 1)]
                .map(|(v, n)| (v.to_string(), n))
        );
        // One value, but not every series carries it.
        assert_eq!(attributes[2].values, [("acme".to_string(), 1)]);
        assert_eq!(attributes[2].series, 1);
        // Ten values: each.
        assert_eq!(
            (attributes[3].distinct, attributes[3].values.len()),
            (10, 10)
        );
    }

    #[tokio::test]
    async fn a_metric_lists_its_points_attributes_and_varying_labels() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let mut uploads = counter(vec![count(&[("stored", "true")], 1, now, 1)]);
        uploads.name = "uploads".into();
        store
            .insert_metrics("default", &export("hello", vec![uploads]))
            .unwrap();
        for service in ["billing", "orders"] {
            let request = export_in(service, ENCORE_SCOPE, vec![gauge("queue", now, 1.0)]);
            store.insert_metrics("default", &request).unwrap();
        }
        let listed = store.list_metrics(None, &app_wide(), &hour()).unwrap();
        let attributes = |name: &str| -> Vec<(String, Vec<(String, u64)>)> {
            listed
                .iter()
                .find(|m| m.metric.name == name)
                .unwrap()
                .attributes
                .iter()
                .map(|a| (a.key.clone(), a.values.clone()))
                .collect()
        };
        // Its one series' point attribute, but not its one service and scope.
        assert_eq!(
            attributes("uploads"),
            [("stored".to_string(), vec![("true".to_string(), 1)])]
        );
        // A shared gauge's services tell its series apart; its one scope none.
        assert_eq!(
            attributes("queue"),
            [(
                SERVICE_NAME.to_string(),
                vec![("billing".to_string(), 1), ("orders".to_string(), 1)]
            )]
        );
    }

    #[tokio::test]
    async fn description_changes_keep_point_order_and_each_points_exemplars() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        // Two stored metric IDs describe the same series. The last export
        // arrives late and must not supply the series' description.
        for (description, time, value) in [
            ("original", now, 2),
            ("updated", now, 3),
            ("original", now - S, 1),
        ] {
            let mut point = count(&[], 1, time, value);
            if value == 2 {
                point.exemplars = [now - 1, now - 2]
                    .map(|time_unix_nano| Exemplar {
                        time_unix_nano,
                        value: Some(exemplar::Value::AsInt(2)),
                        ..Default::default()
                    })
                    .into();
            }
            let mut metric = counter(vec![point]);
            metric.description = description.into();
            store
                .insert_metrics("default", &export("shop", vec![metric]))
                .unwrap();
        }

        // More stored series than recent points, so the time index wins.
        let old = ["a", "b", "c"].map(|v| count(&[("old", v)], 1, now - 300 * S, 1));
        store
            .insert_metrics("default", &export("shop", vec![counter(old.into())]))
            .unwrap();
        let request = MetricQuery {
            window: Window::last(60 * S, 0),
            ..query("orders")
        };
        let series = store.get_metric(&request).unwrap();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].metric.description, "updated");
        assert_eq!(numbers(&series[0]), [1.0, 2.0, 3.0]);
        let points = &series[0].points;
        assert!(points[0].exemplars.is_empty());
        assert_eq!(
            points[1]
                .exemplars
                .iter()
                .map(|e| e.time_unix_nanos)
                .collect::<Vec<_>>(),
            [now - 2, now - 1]
        );
        assert!(points[2].exemplars.is_empty());

        // Enough unrelated points to take the busy-window path. Both
        // access paths must return the same series and exemplars.
        let mut unrelated = counter((0..5).map(|i| count(&[], 1, now - i, 1)).collect());
        unrelated.name = "other".into();
        store
            .insert_metrics("default", &export("shop", vec![unrelated]))
            .unwrap();
        assert_eq!(store.get_metric(&request).unwrap(), series);
    }

    #[tokio::test]
    async fn a_metric_is_read_as_its_series() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let paid = [("status", "paid"), ("region", "eu")];
        let open = [("region", "eu"), ("status", "open")];
        for (i, t) in [now - 20 * S, now - 10 * S, now].into_iter().enumerate() {
            let n = i as i64 + 1;
            store
                .insert_metrics(
                    "default",
                    &export(
                        "orders",
                        vec![
                            counter(vec![count(&paid, 1, t, n), count(&open, 1, t, 10 * n)]),
                            histogram(t, vec![0, 1, 0, 0], Some(i as u8 + 1)),
                        ],
                    ),
                )
                .unwrap();
        }
        store
            .insert_metrics(
                "default",
                &export("billing", vec![counter(vec![count(&[], 1, now, 99)])]),
            )
            .unwrap();

        let series = store.get_metric(&query("orders")).unwrap();
        // The most active first.
        let shape: Vec<_> = series.iter().map(labels).collect();
        assert_eq!(
            shape,
            [
                "otel.scope.name=shop region=eu service.name=orders status=open",
                "otel.scope.name=shop region=eu service.name=orders status=paid",
                "otel.scope.name=shop service.name=billing",
            ]
        );
        assert!(series.iter().all(|s| s.metric.service.is_empty()
            && s.metric.scope == "shop"
            && s.services == ["billing", "orders"]));
        assert_eq!(numbers(&series[0]), [10.0, 20.0, 30.0]);
        assert_eq!(series[0].points[0].start_unix_nanos, 1);
        assert_eq!(series[0].points[2].time_unix_nanos, now);

        // Narrowed by a resource's label, a point's and time.
        let narrowed = store
            .get_metric(&MetricQuery {
                labels: vec![pair(SERVICE_NAME, "orders"), pair("status", "paid")],
                window: Window {
                    from_unix_nanos: now - 15 * S,
                    to_unix_nanos: now,
                    buckets: 0,
                },
                ..query("orders")
            })
            .unwrap();
        assert_eq!(narrowed.len(), 1);
        assert_eq!(numbers(&narrowed[0]), [2.0, 3.0]);
        // Measured from the point before the window.
        assert_eq!(narrowed[0].stats.increase, Some(2.0));

        // Stats only, unless points are asked for.
        let stats = store
            .get_metric(&MetricQuery {
                points: false,
                ..query("orders")
            })
            .unwrap();
        assert!(stats.iter().all(|s| s.points.is_empty()));

        // A histogram's points keep their buckets and exemplars.
        let latency = store.get_metric(&query("latency")).unwrap();
        assert_eq!(latency.len(), 1);
        let point = &latency[0].points[2];
        assert_eq!(
            point.exemplars,
            [ExemplarRow {
                time_unix_nanos: now,
                value: Some(0.3),
                trace_id: Some(vec![3; 16]),
                span_id: Some(vec![3; 8]),
            }]
        );
        let Some(PointValue::Distribution(d)) = &point.value else {
            panic!("a histogram has a distribution");
        };
        assert_eq!(
            d.buckets[1],
            Bucket {
                lower: 0.1,
                upper: 0.5,
                count: 1
            }
        );
        assert!(store.get_metric(&query("unknown")).unwrap().is_empty());
    }

    /// A gauge of `name` at `time`.
    fn gauge(name: &str, time: u64, value: f64) -> Metric {
        Metric {
            name: name.into(),
            data: Some(metric::Data::Gauge(Gauge {
                data_points: vec![NumberDataPoint {
                    time_unix_nano: time,
                    value: Some(number_data_point::Value::AsDouble(value)),
                    ..Default::default()
                }],
            })),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_gauges_series_of_two_scopes_are_kept_apart() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        for (scope, depth) in [("shop", 3.0), ("worker", 5.0)] {
            let request = export_in("orders", scope, vec![gauge("depth", now, depth)]);
            store.insert_metrics("default", &request).unwrap();
        }
        let listed = store.list_metrics(None, &app_wide(), &hour()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            (listed[0].series_count, listed[0].stats.last),
            (2, Some(8.0))
        );

        let series = store.get_metric(&query("depth")).unwrap();
        let series: Vec<_> = series
            .iter()
            .map(|s| (label(s, SCOPE_NAME), numbers(s)))
            .collect();
        assert_eq!(series, [("shop", vec![3.0]), ("worker", vec![5.0])]);
    }

    /// The app-wide `orders`, `latency` and `queue`, and the built-in
    /// `db.client.operation.duration`, of the services `billing` and `orders`
    /// in the scope `encore`, `billing` exporting between `orders`' exports,
    /// and `orders` in the scope `shop` of both.
    async fn recorded_by_two_services() -> (TraceStore, u64) {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let paid = [("status", "paid")];
        let encore = |service: &str, t: u64, n: i64, counts: Vec<u64>, depth: f64| {
            export_in(
                service,
                ENCORE_SCOPE,
                vec![
                    counter(vec![count(&paid, 1, t, n)]),
                    histogram(t, counts.clone(), Some(n as u8)),
                    gauge("queue", t, depth),
                    Metric {
                        name: "db.client.operation.duration".into(),
                        ..histogram(t, counts, None)
                    },
                ],
            )
        };
        for request in [
            encore("orders", now - 20 * S, 1, vec![1, 0, 0, 0], 3.0),
            encore("billing", now - 15 * S, 10, vec![0, 1, 0, 0], 5.0),
            encore("orders", now - 10 * S, 2, vec![1, 1, 0, 0], 4.0),
            export("orders", vec![counter(vec![count(&[], 1, now, 7)])]),
            export("billing", vec![counter(vec![count(&[], 1, now, 8)])]),
        ] {
            store.insert_metrics("default", &request).unwrap();
        }
        (store, now)
    }

    #[tokio::test]
    async fn a_metric_of_no_service_is_listed_apart_from_an_app_wide_one() {
        let (store, now) = recorded_by_two_services().await;
        let row = |listed: &[MetricSummaryRow], scope: &str| {
            listed
                .iter()
                .find(|m| m.metric.name == "orders" && m.metric.scope == scope)
                .cloned()
                .unwrap()
        };
        let before = store.list_metrics(None, &app_wide(), &hour()).unwrap();
        let app = row(&before, ENCORE_SCOPE);
        store
            .insert_metrics(
                "default",
                &export(
                    "",
                    vec![counter(vec![
                        count(&[], 1, now - 20 * S, 0),
                        count(&[], 1, now, 50),
                    ])],
                ),
            )
            .unwrap();
        let listed = store.list_metrics(None, &app_wide(), &hour()).unwrap();
        assert_eq!(row(&listed, ENCORE_SCOPE), app);
        let own = row(&listed, "shop");
        assert_eq!((own.metric.service.as_str(), own.services.len()), ("", 0));
        assert_eq!(own.stats.increase, Some(50.0));
    }

    #[tokio::test]
    async fn a_metric_is_listed_once_for_each_service_recording_it() {
        let (store, _) = recorded_by_two_services().await;
        let listed = store.list_metrics(None, &app_wide(), &hour()).unwrap();
        let rows: Vec<_> = listed
            .iter()
            .map(|m| {
                (
                    m.metric.name.as_str(),
                    m.metric.scope.as_str(),
                    m.metric.service.as_str(),
                    m.services.join(","),
                    m.scopes.join(","),
                    m.series_count,
                )
            })
            .collect();
        let db = "db.client.operation.duration";
        let s = |s: &str| s.to_string();
        assert_eq!(
            rows,
            [
                // A built-in metric is each service's own: a row of each.
                (
                    db,
                    ENCORE_SCOPE,
                    "billing",
                    s("billing"),
                    s(ENCORE_SCOPE),
                    1
                ),
                (db, ENCORE_SCOPE, "orders", s("orders"), s(ENCORE_SCOPE), 1),
                // An app-wide one is one row of every service recording it.
                (
                    "latency",
                    ENCORE_SCOPE,
                    "",
                    s("billing,orders"),
                    s(ENCORE_SCOPE),
                    1
                ),
                (
                    "orders",
                    ENCORE_SCOPE,
                    "",
                    s("billing,orders"),
                    s(ENCORE_SCOPE),
                    1
                ),
                // The scope `shop`'s of each service are its own.
                ("orders", "shop", "billing", s("billing"), s("shop"), 1),
                ("orders", "shop", "orders", s("orders"), s("shop"), 1),
                // A gauge's series are each service's.
                (
                    "queue",
                    ENCORE_SCOPE,
                    "",
                    s("billing,orders"),
                    s(ENCORE_SCOPE),
                    2
                ),
            ]
        );
        // Each service's increase, added up: orders' 1 since its first.
        assert_eq!(listed[3].stats.increase, Some(1.0));
        let latency = listed[2].stats.distribution.as_ref().unwrap();
        assert_eq!((latency.count, latency.buckets[1].count), (1, 1));
        // Each service's own.
        let db = |i: usize| listed[i].stats.distribution.as_ref().unwrap().count;
        assert_eq!((db(0), db(1)), (0, 1));
        // A gauge's newest values of each service, added up.
        assert_eq!(listed[6].stats.last, Some(9.0));

        // No app-wide metrics: each service's own.
        let own = store
            .list_metrics(Some("default"), &BTreeSet::new(), &hour())
            .unwrap();
        assert!(own.iter().all(|m| !m.metric.service.is_empty()), "{own:#?}");
    }

    #[tokio::test]
    async fn an_app_wide_metrics_series_are_merged_across_services() {
        let (store, now) = recorded_by_two_services().await;

        // One metric whichever scopes record it, its series of each scope.
        let series = store.get_metric(&query("orders")).unwrap();
        let shape: Vec<_> = series.iter().map(labels).collect();
        assert_eq!(
            shape,
            [
                "otel.scope.name=encore.sdk status=paid",
                "otel.scope.name=shop service.name=billing",
                "otel.scope.name=shop service.name=orders",
            ]
        );
        assert!(series.iter().all(|s| s.metric.service.is_empty()
            && s.metric.scope.is_empty()
            && s.services == ["billing", "orders"]
            && s.scopes == [ENCORE_SCOPE, "shop"]));
        let merged = &series[0];
        // At each export of either, each service's latest added up.
        let times: Vec<_> = merged
            .points
            .iter()
            .map(|p| now - p.time_unix_nanos)
            .collect();
        assert_eq!(times, [20 * S, 15 * S, 10 * S]);
        assert_eq!(numbers(merged), [1.0, 11.0, 12.0]);

        // A histogram's buckets are added; its exemplars are those of the
        // points at the time.
        let latency = store.get_metric(&query("latency")).unwrap();
        assert_eq!(latency.len(), 1);
        let counts: Vec<_> = latency[0]
            .points
            .iter()
            .map(|p| match &p.value {
                Some(PointValue::Distribution(d)) => (
                    d.count,
                    d.buckets.iter().map(|b| b.count).collect::<Vec<_>>(),
                ),
                other => panic!("not a distribution: {other:?}"),
            })
            .collect();
        assert_eq!(
            counts,
            [
                (1, vec![1, 0, 0, 0]),
                (2, vec![1, 1, 0, 0]),
                (3, vec![1, 2, 0, 0])
            ]
        );
        let traces: Vec<_> = latency[0]
            .points
            .iter()
            .map(|p| {
                p.exemplars
                    .iter()
                    .map(|e| e.trace_id.clone())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(
            traces,
            [
                vec![Some(vec![1; 16])],
                vec![Some(vec![10; 16])],
                vec![Some(vec![2; 16])]
            ]
        );

        // Grouped by service, each service's own, the most active first.
        let apart = store
            .get_metric(&MetricQuery {
                group_by: Some(vec![SERVICE_NAME.into(), "status".into()]),
                ..query("orders")
            })
            .unwrap();
        let paid: Vec<_> = apart
            .iter()
            .filter(|s| label(s, "status") == "paid")
            .map(|s| (label(s, SERVICE_NAME), numbers(s), s.stats.increase))
            .collect();
        assert_eq!(
            paid,
            [
                ("orders", vec![1.0, 2.0], Some(1.0)),
                ("billing", vec![10.0], Some(0.0))
            ]
        );
        // Folded across scopes: of both.
        assert!(apart.iter().all(|s| label(s, SCOPE_NAME).is_empty()
            && s.metric.scope.is_empty()
            && s.scopes == [ENCORE_SCOPE, "shop"]));

        // Grouped by scope, each scope's apart.
        let by_scope = store
            .get_metric(&MetricQuery {
                group_by: Some(vec![SCOPE_NAME.into()]),
                ..query("orders")
            })
            .unwrap();
        let by_scope: Vec<_> = by_scope
            .iter()
            .map(|s| (label(s, SCOPE_NAME), numbers(s)))
            .collect();
        assert_eq!(
            by_scope,
            [(ENCORE_SCOPE, vec![1.0, 11.0, 12.0]), ("shop", vec![15.0])]
        );

        // Narrowed to a scope, its own.
        let shop = store
            .get_metric(&MetricQuery {
                labels: vec![pair(SCOPE_NAME, "shop")],
                ..query("orders")
            })
            .unwrap();
        assert!(shop.iter().all(|s| s.metric.scope == "shop"), "{shop:#?}");
        assert_eq!(shop.len(), 2);

        // A gauge's values are not added: each service's apart.
        let queue = store.get_metric(&query("queue")).unwrap();
        let queue: Vec<_> = queue
            .iter()
            .map(|s| {
                (
                    s.metric.service.as_str(),
                    label(s, SERVICE_NAME),
                    numbers(s),
                )
            })
            .collect();
        assert_eq!(
            queue,
            [("", "billing", vec![5.0]), ("", "orders", vec![3.0, 4.0])]
        );

        // Narrowed to a service, its own.
        let narrowed = store
            .get_metric(&MetricQuery {
                labels: vec![pair(SERVICE_NAME, "billing")],
                ..query("orders")
            })
            .unwrap();
        assert_eq!(numbers(&narrowed[0]), [10.0]);
        assert_eq!(narrowed[0].services, ["billing"]);

        // A built-in metric's are each service's own.
        let db = store
            .get_metric(&query("db.client.operation.duration"))
            .unwrap();
        let db: Vec<_> = db
            .iter()
            .map(|s| (label(s, SERVICE_NAME), s.points.len()))
            .collect();
        assert_eq!(db, [("orders", 2), ("billing", 1)]);
    }

    /// The minute up to `now`, in six spans of ten seconds.
    fn minute(now: u64) -> Window {
        Window {
            from_unix_nanos: now - 60 * S,
            to_unix_nanos: now,
            buckets: 6,
        }
    }

    #[tokio::test]
    async fn a_counters_increase_counts_a_reset_from_zero() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let restart = now - 25 * S;
        for (service, start, ago, value) in [
            // Before the window: what its first increase is measured from.
            ("orders", 1, 70, 10),
            ("orders", 1, 50, 15),
            ("orders", 1, 30, 25),
            // Restarted.
            ("orders", restart, 20, 3),
            ("orders", restart, 5, 7),
            // Started in the window: all of it.
            ("billing", now - 15 * S, 10, 6),
        ] {
            store
                .insert_metrics(
                    "default",
                    &export(
                        service,
                        vec![counter(vec![count(&[], start, now - ago * S, value)])],
                    ),
                )
                .unwrap();
        }
        let series = store
            .get_metric(&MetricQuery {
                window: minute(now),
                ..query("orders")
            })
            .unwrap();
        let stats: Vec<_> = series
            .iter()
            .map(|s| {
                (
                    label(s, SERVICE_NAME),
                    s.stats.increase,
                    s.stats.trend.clone(),
                )
            })
            .collect();
        assert_eq!(
            stats,
            [
                ("orders", Some(22.0), vec![5.0, 0.0, 10.0, 3.0, 0.0, 4.0]),
                ("billing", Some(6.0), vec![0.0, 0.0, 0.0, 0.0, 6.0, 0.0]),
            ]
        );
        // Points in the window only.
        assert_eq!(numbers(&series[0]), [15.0, 25.0, 3.0, 7.0]);

        // Listed for each service, as its series.
        let listed = store
            .list_metrics(None, &BTreeSet::new(), &minute(now))
            .unwrap();
        let rows: Vec<_> = listed
            .iter()
            .map(|m| (m.metric.service.as_str(), m.stats.increase, m.series_count))
            .collect();
        assert_eq!(rows, [("billing", Some(6.0), 1), ("orders", Some(22.0), 1)]);
        assert_eq!(listed[1].stats.trend, [5.0, 0.0, 10.0, 3.0, 0.0, 4.0]);
    }

    #[tokio::test]
    async fn a_window_shorter_than_the_collection_interval_measures_from_the_point_before() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        for (ago, value) in [(12, 10), (7, 15), (2, 20)] {
            store
                .insert_metrics(
                    "default",
                    &export(
                        "orders",
                        vec![counter(vec![count(&[], 1, now - ago * S, value)])],
                    ),
                )
                .unwrap();
        }
        let window = Window {
            from_unix_nanos: now - 3 * S,
            to_unix_nanos: now,
            buckets: 0,
        };
        let series = store
            .get_metric(&MetricQuery {
                window,
                ..query("orders")
            })
            .unwrap();
        assert_eq!(series[0].stats.increase, Some(5.0));
    }

    #[tokio::test]
    async fn a_window_with_no_points_has_no_stats() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        for (service, start, ago, value) in [
            // Before the window only.
            ("billing", 1, 90, 3),
            ("billing", 1, 70, 5),
            // A stream before the window only, and one in it.
            ("orders", 1, 90, 10),
            ("orders", 1, 70, 15),
            ("orders", now - 50 * S, 40, 4),
        ] {
            store
                .insert_metrics(
                    "default",
                    &export(
                        service,
                        vec![counter(vec![count(&[], start, now - ago * S, value)])],
                    ),
                )
                .unwrap();
        }
        for ago in [90, 70] {
            store
                .insert_metrics(
                    "default",
                    &export(
                        "orders",
                        vec![histogram(now - ago * S, vec![1, 0, 0, 0], None)],
                    ),
                )
                .unwrap();
        }
        let increases: Vec<_> = store
            .get_metric(&MetricQuery {
                window: minute(now),
                ..query("orders")
            })
            .unwrap()
            .iter()
            .map(|s| (label(s, SERVICE_NAME).to_string(), s.stats.increase))
            .collect();
        assert_eq!(
            increases,
            [("orders".into(), Some(4.0)), ("billing".into(), None)]
        );
        let latency = store
            .get_metric(&MetricQuery {
                window: minute(now),
                ..query("latency")
            })
            .unwrap();
        assert!(latency[0].stats.distribution.is_none());
    }

    #[tokio::test]
    async fn a_histograms_window_holds_the_measurements_made_in_it() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        for (ago, counts, trace, value) in [
            (70, vec![1, 0, 0, 0], None, 0.0),
            (40, vec![1, 2, 0, 0], Some(2), 0.9),
            (10, vec![1, 2, 1, 0], Some(3), 0.6),
        ] {
            let mut metric = histogram(now - ago * S, counts, trace);
            if let Some(metric::Data::Histogram(h)) = &mut metric.data {
                for e in &mut h.data_points[0].exemplars {
                    e.value = Some(exemplar::Value::AsDouble(value));
                }
            }
            store
                .insert_metrics("default", &export("orders", vec![metric]))
                .unwrap();
        }
        let series = store
            .get_metric(&MetricQuery {
                window: minute(now),
                ..query("latency")
            })
            .unwrap();
        let stats = &series[0].stats;
        let d = stats.distribution.as_ref().unwrap();
        let counts: Vec<_> = d.buckets.iter().map(|b| b.count).collect();
        assert_eq!((d.count, counts), (3, vec![0, 2, 1, 0]));
        // The greatest measurement is in (0.5, 1]: its bound.
        assert_eq!(d.quantile(1.0), Some(1.0));
        assert_eq!(stats.trend, [0.0, 2.0, 0.0, 0.0, 1.0, 0.0]);
        // The greatest exemplar's.
        let exemplar = stats.exemplar.as_ref().unwrap();
        assert_eq!(exemplar.trace_id, Some(vec![2; 16]));
    }

    #[tokio::test]
    async fn a_gauges_window_holds_its_values() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        for (ago, value) in [(70, 9.0), (30, 1.0), (25, 5.0), (5, 2.0)] {
            store
                .insert_metrics(
                    "default",
                    &export("orders", vec![gauge("depth", now - ago * S, value)]),
                )
                .unwrap();
        }
        let series = store
            .get_metric(&MetricQuery {
                window: minute(now),
                ..query("depth")
            })
            .unwrap();
        let stats = &series[0].stats;
        assert_eq!(
            (stats.last, stats.min, stats.max),
            (Some(2.0), Some(1.0), Some(5.0))
        );
        // Held over a span with none; NaN before the first.
        assert!(
            stats.trend[..2].iter().all(|v| v.is_nan()),
            "{:?}",
            stats.trend
        );
        assert_eq!(stats.trend[2..], [1.0, 5.0, 5.0, 2.0]);
    }

    #[tokio::test]
    async fn non_finite_values_are_left_out_of_stats() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let double = |time, value| NumberDataPoint {
            start_time_unix_nano: 1,
            time_unix_nano: time,
            value: Some(number_data_point::Value::AsDouble(value)),
            ..Default::default()
        };
        for (ago, value) in [
            (50, 10.0),
            (40, f64::INFINITY),
            (30, f64::NAN),
            (20, 15.0),
            (10, f64::NEG_INFINITY),
        ] {
            let t = now - ago * S;
            store
                .insert_metrics(
                    "default",
                    &export(
                        "orders",
                        vec![counter(vec![double(t, value)]), gauge("depth", t, value)],
                    ),
                )
                .unwrap();
        }
        let get = |name: &str| {
            store
                .get_metric(&MetricQuery {
                    window: minute(now),
                    ..query(name)
                })
                .unwrap()
                .remove(0)
                .stats
        };
        let orders = get("orders");
        assert_eq!(orders.increase, Some(5.0));
        assert_eq!(orders.trend, [0.0, 0.0, 0.0, 5.0, 0.0, 0.0]);
        let depth = get("depth");
        assert_eq!(
            (depth.last, depth.min, depth.max),
            (Some(15.0), Some(10.0), Some(15.0))
        );
        assert_eq!(depth.trend, [10.0, 10.0, 10.0, 15.0, 15.0, 15.0]);
    }

    #[tokio::test]
    async fn series_are_folded_but_for_the_keys_grouped_by() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let start = now - 30 * S;
        for (service, status, region, value) in [
            ("orders", "paid", "eu", 3),
            ("orders", "paid", "us", 4),
            ("orders", "open", "eu", 1),
            ("billing", "paid", "eu", 5),
        ] {
            store
                .insert_metrics(
                    "default",
                    &export(
                        service,
                        vec![counter(vec![count(
                            &[("status", status), ("region", region)],
                            start,
                            now - 10 * S,
                            value,
                        )])],
                    ),
                )
                .unwrap();
        }
        let grouped = |keys: &[&str]| {
            store
                .get_metric(&MetricQuery {
                    window: minute(now),
                    group_by: Some(keys.iter().map(|k| k.to_string()).collect()),
                    ..query("orders")
                })
                .unwrap()
                .into_iter()
                .map(|s| (labels(&s), s.stats.increase.unwrap()))
                .collect::<Vec<_>>()
        };
        let row = |labels: &str, n: f64| (labels.to_string(), n);
        // Across services, though neither is an app-wide metric.
        assert_eq!(
            grouped(&["status"]),
            [row("status=paid", 12.0), row("status=open", 1.0)]
        );
        assert_eq!(
            grouped(&[SERVICE_NAME, "region"]),
            [
                row("region=eu service.name=billing", 5.0),
                row("region=eu service.name=orders", 4.0),
                row("region=us service.name=orders", 4.0),
            ]
        );
        assert_eq!(grouped(&[]), [row("", 13.0)]);
    }

    /// An export of `metrics` from a resource of `resource` in the scope
    /// `scope`.
    fn export_from(
        resource: &[(&str, &str)],
        scope: InstrumentationScope,
        metrics: Vec<Metric>,
    ) -> ExportMetricsServiceRequest {
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: resource.iter().map(|(k, v)| kv(k, v)).collect(),
                    ..Default::default()
                }),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(scope),
                    metrics,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    fn scope(name: &str) -> InstrumentationScope {
        InstrumentationScope {
            name: name.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_series_is_labelled_by_its_resource_and_scope() {
        let store = TraceStore::in_memory().await.unwrap();
        let resource = [
            (SERVICE_NAME, "orders"),
            (SERVICE_INSTANCE_ID, "a1"),
            ("host.name", "box"),
            ("process.pid", "42"),
        ];
        let shop = InstrumentationScope {
            version: "1.2".into(),
            ..scope("shop")
        };
        let point = count(&[("status", "paid")], 1, now_nanos(), 3);
        store
            .insert_metrics(
                "default",
                &export_from(&resource, shop, vec![counter(vec![point])]),
            )
            .unwrap();
        let get = |wanted: Vec<(String, String)>, group_by: Option<&[&str]>| {
            store
                .get_metric(&MetricQuery {
                    labels: wanted,
                    group_by: group_by.map(|keys| keys.iter().map(|k| k.to_string()).collect()),
                    ..query("orders")
                })
                .unwrap()
                .iter()
                .map(labels)
                .collect::<Vec<_>>()
        };
        // Told apart by its service, scope and attributes.
        assert_eq!(
            get(Vec::new(), None),
            ["otel.scope.name=shop service.name=orders status=paid"]
        );
        // Every resource attribute and the scope's version are labels too.
        let every = [
            SERVICE_NAME,
            SERVICE_INSTANCE_ID,
            SCOPE_NAME,
            SCOPE_VERSION,
            "host.name",
            "process.pid",
            "status",
        ];
        assert_eq!(
            get(Vec::new(), Some(&every)),
            [
                "host.name=box otel.scope.name=shop otel.scope.version=1.2 process.pid=42 \
              service.instance.id=a1 service.name=orders status=paid"
            ]
        );
        assert_eq!(get(vec![pair(SERVICE_INSTANCE_ID, "a1")], None).len(), 1);
        assert_eq!(
            get(
                vec![pair(SCOPE_VERSION, "1.2"), pair("status", "paid")],
                None
            )
            .len(),
            1
        );
        assert_eq!(get(vec![pair("host.name", "box")], None).len(), 1);
        assert!(get(vec![pair("host.name", "other")], None).is_empty());
        assert!(get(vec![pair(SERVICE_INSTANCE_ID, "b2")], None).is_empty());
    }

    #[tokio::test]
    async fn a_point_attribute_wins_over_a_resource_label_of_its_key() {
        let store = TraceStore::in_memory().await.unwrap();
        let point = count(&[(SERVICE_NAME, "checkout")], 1, now_nanos(), 3);
        store
            .insert_metrics("default", &export("orders", vec![counter(vec![point])]))
            .unwrap();
        let get = |labels: Vec<(String, String)>| {
            store
                .get_metric(&MetricQuery {
                    labels,
                    ..query("orders")
                })
                .unwrap()
        };
        let series = get(Vec::new());
        assert_eq!(
            series.iter().map(labels).collect::<Vec<_>>(),
            ["otel.scope.name=shop service.name=checkout"]
        );
        // Its resource's still records it.
        assert_eq!(series[0].services, ["orders"]);
        assert_eq!(get(vec![pair(SERVICE_NAME, "checkout")]).len(), 1);
        assert!(get(vec![pair(SERVICE_NAME, "orders")]).is_empty());
    }

    #[tokio::test]
    async fn a_restarted_process_is_one_series_unless_told_apart_by_its_instance() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let restart = now - 35 * S;
        for (instance, start, ago, total, depth) in [
            ("a1", 1, 50, 10, 4.0),
            ("a1", 1, 40, 15, 4.0),
            ("b2", restart, 30, 3, 6.0),
            ("b2", restart, 20, 7, 6.0),
        ] {
            let t = now - ago * S;
            let resource = [(SERVICE_NAME, "orders"), (SERVICE_INSTANCE_ID, instance)];
            let metrics = vec![
                counter(vec![count(&[], start, t, total)]),
                gauge("depth", t, depth),
            ];
            store
                .insert_metrics("default", &export_from(&resource, scope("shop"), metrics))
                .unwrap();
        }
        let get = |name: &str, labels: Vec<(String, String)>, group_by: Option<Vec<String>>| {
            store
                .get_metric(&MetricQuery {
                    labels,
                    group_by,
                    window: minute(now),
                    ..query(name)
                })
                .unwrap()
        };
        // The points of one, then the other: not added up.
        let orders = get("orders", Vec::new(), None);
        assert_eq!(orders.len(), 1);
        assert_eq!(numbers(&orders[0]), [10.0, 15.0, 3.0, 7.0]);
        // The restart counted from zero.
        assert_eq!(orders[0].stats.increase, Some(12.0));
        let depth = get("depth", Vec::new(), None);
        assert_eq!(depth.len(), 1);
        assert_eq!(depth[0].stats.last, Some(6.0));

        let by_instance = get("orders", Vec::new(), Some(vec![SERVICE_INSTANCE_ID.into()]));
        let by_instance: Vec<_> = by_instance
            .iter()
            .map(|s| (labels(s), s.stats.increase))
            .collect();
        assert_eq!(
            by_instance,
            [
                ("service.instance.id=b2".to_string(), Some(7.0)),
                ("service.instance.id=a1".to_string(), Some(5.0)),
            ]
        );
        let b2 = get("orders", vec![pair(SERVICE_INSTANCE_ID, "b2")], None);
        assert_eq!(b2[0].stats.increase, Some(7.0));

        // Listed as one series.
        let listed = store
            .list_metrics(None, &BTreeSet::new(), &minute(now))
            .unwrap();
        let counts: Vec<_> = listed
            .iter()
            .map(|m| (m.metric.name.as_str(), m.series_count, m.stats.last))
            .collect();
        assert_eq!(counts, [("depth", 1, Some(6.0)), ("orders", 1, None)]);
    }

    /// Two recorders of one series, as a run's gateways, exporting in turn:
    /// `first`'s from 100s ago, at 50s, 40s, … ago, adding 2 each time;
    /// `second`'s from 95s ago, at 45s, 35s, … ago, adding 1 each time.
    async fn recorded_concurrently(
        store: &TraceStore,
        now: u64,
        first: (&str, &[(&str, &str)]),
        second: (&str, &[(&str, &str)]),
    ) {
        for i in 0..5 {
            for (workspace, resource, start, ago, value) in [
                (first.0, first.1, 100, 50 - 10 * i, 10 + 2 * i),
                (second.0, second.1, 95, 45 - 10 * i, 100 + i),
            ] {
                let point = count(&[], now - start * S, now - ago * S, value as i64);
                store
                    .insert_metrics(
                        workspace,
                        &export_from(resource, scope("shop"), vec![counter(vec![point])]),
                    )
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn concurrent_recorders_of_a_series_add_their_own_increases() {
        let now = now_nanos();
        let a1 = [(SERVICE_NAME, "orders"), (SERVICE_INSTANCE_ID, "a1")];
        let b2 = [(SERVICE_NAME, "orders"), (SERVICE_INSTANCE_ID, "b2")];
        for (first, second) in [
            (&a1, &b2),
            // One resource: told apart by their start.
            (&a1, &a1),
        ] {
            let store = TraceStore::in_memory().await.unwrap();
            recorded_concurrently(&store, now, ("default", first), ("default", second)).await;
            let series = store
                .get_metric(&MetricQuery {
                    window: minute(now),
                    ..query("orders")
                })
                .unwrap();
            assert_eq!(series.len(), 1);
            // 4 × 2 and 4 × 1, each from its first point in the window.
            assert_eq!(series[0].stats.increase, Some(12.0), "{second:?}");
            assert_eq!(series[0].stats.trend, [0.0, 2.0, 3.0, 3.0, 3.0, 1.0]);
            // Their latest values added up.
            assert_eq!(
                numbers(&series[0]),
                [
                    10.0, 110.0, 112.0, 113.0, 115.0, 116.0, 118.0, 119.0, 121.0, 122.0
                ]
            );
            let listed = store
                .list_metrics(None, &BTreeSet::new(), &minute(now))
                .unwrap();
            assert_eq!(listed[0].stats.increase, Some(12.0));
        }
    }

    #[tokio::test]
    async fn checkouts_sharing_a_store_add_their_own_increases() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let resource = [(SERVICE_NAME, "orders")];
        recorded_concurrently(&store, now, ("a", &resource), ("b", &resource)).await;
        let increase = |workspace: Option<&str>| {
            store
                .get_metric(&MetricQuery {
                    workspace: workspace.map(String::from),
                    window: minute(now),
                    ..query("orders")
                })
                .unwrap()[0]
                .stats
                .increase
        };
        assert_eq!(increase(None), Some(12.0));
        assert_eq!(increase(Some("a")), Some(8.0));
        assert_eq!(increase(Some("b")), Some(4.0));
    }

    #[tokio::test]
    async fn a_gauge_adds_the_streams_reporting_but_not_one_restarted() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        for (service, instance, ago, value) in [
            // Concurrent.
            ("orders", "a1", 50, 4.0),
            ("orders", "b2", 45, 6.0),
            ("orders", "a1", 30, 4.0),
            ("orders", "b2", 25, 6.0),
            ("orders", "a1", 10, 4.0),
            ("orders", "b2", 5, 6.0),
            // c3 restarted as d4.
            ("billing", "c3", 50, 4.0),
            ("billing", "c3", 40, 4.0),
            ("billing", "d4", 30, 6.0),
            ("billing", "d4", 20, 6.0),
            // e5 stopped over a minute before f6's latest.
            ("shipping", "e5", 600, 4.0),
            ("shipping", "f6", 590, 6.0),
            ("shipping", "e5", 300, 4.0),
            ("shipping", "f6", 290, 6.0),
            ("shipping", "f6", 5, 6.0),
        ] {
            let resource = [(SERVICE_NAME, service), (SERVICE_INSTANCE_ID, instance)];
            let metrics = vec![gauge("depth", now - ago * S, value)];
            store
                .insert_metrics("default", &export_from(&resource, scope("shop"), metrics))
                .unwrap();
        }
        let series = store.get_metric(&query("depth")).unwrap();
        let stats: Vec<_> = series
            .iter()
            .map(|s| (label(s, SERVICE_NAME), s.stats.last, s.stats.max))
            .collect();
        assert_eq!(
            stats,
            [
                ("billing", Some(6.0), Some(6.0)),
                ("orders", Some(10.0), Some(10.0)),
                ("shipping", Some(6.0), Some(10.0)),
            ]
        );
    }

    #[tokio::test]
    async fn a_histogram_point_of_more_buckets_than_bounds_is_dropped() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let mut metric = histogram(now - S, vec![1, 0, 0, 0], None);
        if let Some(metric::Data::Histogram(h)) = &mut metric.data {
            let mut malformed = h.data_points[0].clone();
            malformed.time_unix_nano = now;
            malformed.explicit_bounds = vec![0.1];
            h.data_points.push(malformed);
        }
        store
            .insert_metrics("default", &export("orders", vec![metric]))
            .unwrap();
        let series = store.get_metric(&query("latency")).unwrap();
        assert_eq!(series[0].points.len(), 1);

        // Stored anyway, it is read without its buckets.
        let point = HistogramDataPoint {
            count: 1,
            bucket_counts: vec![0, 0, 1],
            explicit_bounds: vec![0.1],
            ..Default::default()
        };
        let stored = StoredPoint {
            kind: Some(MetricKind::Histogram),
            time: now,
            value: None,
            count: Some(1),
            sum: None,
            min: None,
            max: None,
            point: point.encode_to_vec(),
        };
        let Some(PointValue::Distribution(d)) = stored.value().unwrap() else {
            panic!("a histogram has a distribution");
        };
        assert_eq!((d.count, d.buckets.len()), (1, 0));
    }

    #[tokio::test]
    async fn an_exponential_histogram_keeps_its_buckets() {
        let store = TraceStore::in_memory().await.unwrap();
        let metric = Metric {
            name: "size".into(),
            data: Some(metric::Data::ExponentialHistogram(ExponentialHistogram {
                data_points: vec![ExponentialHistogramDataPoint {
                    time_unix_nano: now_nanos(),
                    count: 6,
                    scale: 0,
                    zero_count: 1,
                    positive: Some(Buckets {
                        offset: 1,
                        bucket_counts: vec![2, 3],
                    }),
                    ..Default::default()
                }],
                aggregation_temporality: AggregationTemporality::Delta as i32,
            })),
            ..Default::default()
        };
        store
            .insert_metrics("default", &export("files", vec![metric]))
            .unwrap();
        let series = store.get_metric(&query("size")).unwrap();
        assert_eq!(series[0].metric.kind, MetricKind::ExponentialHistogram);
        let Some(PointValue::Distribution(d)) = &series[0].points[0].value else {
            panic!("an exponential histogram has a distribution");
        };
        let bounds: Vec<_> = d
            .buckets
            .iter()
            .map(|b| (b.lower, b.upper, b.count))
            .collect();
        assert_eq!(bounds, [(0.0, 0.0, 1), (2.0, 4.0, 2), (4.0, 8.0, 3)]);
    }

    #[tokio::test]
    async fn an_exponential_histograms_window_holds_its_measurements_across_scales() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        // Downscaled from 1 to 0 between points.
        for (ago, scale, offset, counts) in [(70, 1, 2, vec![1, 1]), (10, 0, 1, vec![3, 1])] {
            let metric = Metric {
                name: "size".into(),
                data: Some(metric::Data::ExponentialHistogram(ExponentialHistogram {
                    data_points: vec![ExponentialHistogramDataPoint {
                        start_time_unix_nano: 1,
                        time_unix_nano: now - ago * S,
                        count: counts.iter().sum(),
                        scale,
                        positive: Some(Buckets {
                            offset,
                            bucket_counts: counts,
                        }),
                        ..Default::default()
                    }],
                    aggregation_temporality: AggregationTemporality::Cumulative as i32,
                })),
                ..Default::default()
            };
            store
                .insert_metrics("default", &export("files", vec![metric]))
                .unwrap();
        }
        let series = store
            .get_metric(&MetricQuery {
                window: minute(now),
                ..query("size")
            })
            .unwrap();
        let d = series[0].stats.distribution.as_ref().unwrap();
        let buckets: Vec<_> = d
            .buckets
            .iter()
            .map(|b| (b.lower, b.upper, b.count))
            .collect();
        assert_eq!(d.count, 2);
        assert_eq!(buckets, [(2.0, 4.0, 1), (4.0, 8.0, 1)]);
    }

    #[test]
    fn quantiles_are_estimated_within_buckets() {
        let d = Distribution {
            count: 10,
            min: Some(0.0),
            max: Some(3.0),
            buckets: vec![
                Bucket {
                    lower: f64::NEG_INFINITY,
                    upper: 1.0,
                    count: 5,
                },
                Bucket {
                    lower: 1.0,
                    upper: 2.0,
                    count: 4,
                },
                Bucket {
                    lower: 2.0,
                    upper: f64::INFINITY,
                    count: 1,
                },
            ],
            ..Default::default()
        };
        assert_eq!(d.quantile(0.5), Some(1.0));
        assert_eq!(d.quantile(0.7), Some(1.5));
        // The last bucket is bounded by the maximum.
        assert_eq!(d.quantile(0.95), Some(2.5));
        assert_eq!(Distribution::default().quantile(0.5), None);
        let summary = Distribution {
            quantiles: vec![(0.5, 42.0)],
            ..Default::default()
        };
        assert_eq!(summary.quantile(0.5), Some(42.0));
    }

    #[tokio::test]
    async fn points_older_than_an_hour_are_pruned() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        let old = now - KEEP_NANOS - S;
        store
            .insert_metrics(
                "default",
                &export(
                    "orders",
                    vec![
                        counter(vec![count(&[], 1, old, 1), count(&[], 1, now, 2)]),
                        histogram(old, vec![1, 0, 0, 0], Some(1)),
                    ],
                ),
            )
            .unwrap();
        store.gc_metrics().unwrap();

        let listed = store.list_metrics(None, &BTreeSet::new(), &hour()).unwrap();
        assert_eq!(listed.len(), 1, "a metric with no points left goes");
        assert_eq!(
            numbers(&store.get_metric(&query("orders")).unwrap()[0]),
            [2.0]
        );
        let left = |table: &str| -> i64 {
            store
                .conn()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(left("metrics"), 1);
        assert_eq!(left("metric_points"), 1);
        assert_eq!(left("metric_exemplars"), 0);
    }

    #[tokio::test]
    async fn the_oldest_points_over_the_cap_are_pruned() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        for (i, status) in ["paid", "open", "open"].into_iter().enumerate() {
            let t = now - (10 - i as u64) * S;
            store
                .insert_metrics(
                    "default",
                    &export(
                        "orders",
                        vec![
                            counter(vec![count(&[("status", status)], 1, t, i as i64)]),
                            histogram(t, vec![1, 0, 0, 0], Some(1)),
                        ],
                    ),
                )
                .unwrap();
        }
        store.gc_metrics_over(3).unwrap();

        let left = |table: &str| -> i64 {
            store
                .conn()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(left("metric_points"), 3);
        assert_eq!(left("metric_exemplars"), 2);
        // The series `status=paid` has no points left.
        let listed = store.list_metrics(None, &BTreeSet::new(), &hour()).unwrap();
        let orders = listed.iter().find(|m| m.metric.name == "orders").unwrap();
        assert_eq!(orders.series_count, 1);
    }

    #[tokio::test]
    async fn clearing_a_checkout_drops_its_metrics() {
        let store = TraceStore::in_memory().await.unwrap();
        let now = now_nanos();
        for workspace in ["default", "feature"] {
            store
                .insert_metrics(
                    workspace,
                    &export("orders", vec![histogram(now, vec![1, 0, 0, 0], Some(1))]),
                )
                .unwrap();
        }
        store.clear("default").unwrap();
        let listed = |workspace| store.list_metrics(Some(workspace), &BTreeSet::new(), &hour());
        assert!(listed("default").unwrap().is_empty());
        assert_eq!(listed("feature").unwrap().len(), 1);
        let exemplars: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM metric_exemplars", [], |r| r.get(0))
            .unwrap();
        assert_eq!(exemplars, 1);
    }

    #[tokio::test]
    async fn the_local_receiver_stores_what_it_is_sent() {
        use encore_telemetry::otlp::collector::metrics::v1::metrics_service_client::MetricsServiceClient;
        let store = TraceStore::in_memory().await.unwrap();
        let receiver =
            super::super::receiver::spawn_local_receiver(store.clone(), "feature".into())
                .await
                .unwrap();
        let mut client = MetricsServiceClient::connect(receiver.endpoint())
            .await
            .unwrap();
        client
            .export(export(
                "orders",
                vec![counter(vec![count(&[], 1, now_nanos(), 5)])],
            ))
            .await
            .unwrap();
        drop(client);
        receiver.stop().await;

        let listed = store
            .list_metrics(Some("feature"), &BTreeSet::new(), &hour())
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].metric.name, "orders");
        assert!(
            store
                .list_metrics(Some("default"), &BTreeSet::new(), &hour())
                .unwrap()
                .is_empty()
        );
    }
}
