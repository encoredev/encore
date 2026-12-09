//! A destination's temporality: the provider collects deltas, which a
//! cumulative destination is sent as each series' running state.

use std::borrow::Cow;
use std::mem::{discriminant, Discriminant};
use std::time::SystemTime;

use opentelemetry::{InstrumentationScope, KeyValue};
use rustc_hash::FxHashMap;

use super::attributes;
use super::{
    Data, Exemplar, HistogramValue, InstrumentKind, Metric, NumberValue, Point, ScopeMetrics,
    Temporality, TemporalityPreference, CARDINALITY_LIMIT, OVERFLOW_ATTRIBUTE,
};

/// Puts a provider's collections, deltas, in the temporality a
/// destination's preference gives each instrument kind.
///
/// Delta points pass as they are. Cumulative points hold each series'
/// running state from its first point: sums add up, an observable one
/// starting over from a point starting after the last one ended (its source
/// restarted); histograms add up
/// their bucket counts, counts and sums, and keep the least minimum and
/// the greatest maximum; gauges keep the last value. Once measured, a
/// synchronous instrument's series is reported at every collection; an
/// observable instrument's only when observed, kept when not, up to the
/// limit, and going on from its state when observed again. Each instrument
/// keeps at most
/// [`CARDINALITY_LIMIT`] series besides the overflow series, a synchronous
/// instrument's over their lifetime, an observable one's per collection;
/// the points of others add to the overflow series, attributed
/// `otel.metric.overflow=true`, their exemplars keeping their attributes.
#[derive(Debug)]
pub(crate) struct Converter {
    preference: TemporalityPreference,
    limit: usize,
    scopes: Vec<Scope>,
}

#[derive(Debug)]
struct Scope {
    scope: InstrumentationScope,
    streams: Vec<Stream>,
    /// This collection's metrics passing as they are.
    deltas: Vec<Metric>,
}

/// An instrument's cumulative series.
#[derive(Debug)]
struct Stream {
    name: Cow<'static, str>,
    description: Cow<'static, str>,
    unit: Cow<'static, str>,
    kind: InstrumentKind,
    shape: Shape,
    /// A sum's.
    monotonic: bool,
    /// By attribute hash.
    series: FxHashMap<u64, Vec<Series>>,
    /// An observable instrument's series not observed this collection, up
    /// to the limit, by attribute hash, those observed again moving back to
    /// `series`.
    previous: FxHashMap<u64, Vec<Series>>,
    /// Series counted against the limit: all but the overflow series.
    counted: usize,
}

/// What a stream's points hold, telling apart instruments recording
/// different numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Number(Discriminant<NumberValue>),
    Histogram,
}

#[derive(Debug)]
struct Series {
    attributes: Vec<KeyValue>,
    start: SystemTime,
    /// The last point's.
    time: SystemTime,
    value: Value,
    /// This collection's.
    exemplars: Vec<Exemplar>,
}

#[derive(Debug, Clone)]
enum Value {
    Number(NumberValue),
    Histogram(HistogramValue),
}

impl Converter {
    pub fn new(preference: TemporalityPreference) -> Self {
        Self::with_limit(preference, CARDINALITY_LIMIT)
    }

    /// A converter keeping `limit` series per instrument besides the
    /// overflow series.
    pub fn with_limit(preference: TemporalityPreference, limit: usize) -> Self {
        Converter {
            preference,
            limit,
            scopes: Vec::new(),
        }
    }

    /// Accumulates a collection until this reader exports.
    pub fn accumulate(&mut self, scopes: Vec<ScopeMetrics>) {
        for stream in self.scopes.iter_mut().flat_map(|s| &mut s.streams) {
            stream.begin(self.limit);
        }
        for ScopeMetrics { scope, metrics } in scopes {
            let i = match self.scopes.iter().position(|s| s.scope == scope) {
                Some(i) => i,
                None => {
                    self.scopes.push(Scope {
                        scope,
                        streams: Vec::new(),
                        deltas: Vec::new(),
                    });
                    self.scopes.len() - 1
                }
            };
            for metric in metrics {
                self.scopes[i].update(metric, self.limit);
            }
        }
    }

    /// Exports accumulated measurements, resetting delta instruments.
    pub fn drain(&mut self) -> Vec<ScopeMetrics> {
        let time = SystemTime::now();
        let preference = self.preference;
        let metrics = self
            .scopes
            .iter_mut()
            .filter_map(|scope| scope.collect(time))
            .map(|mut scope| {
                for metric in &mut scope.metrics {
                    let desired = preference.temporality(metric.kind);
                    match &mut metric.data {
                        Data::Sum { temporality, .. } | Data::Histogram { temporality, .. } => {
                            *temporality = desired
                        }
                        Data::Gauge { .. } => {}
                    }
                }
                scope
            })
            .collect();
        for scope in &mut self.scopes {
            scope
                .streams
                .retain(|stream| preference.temporality(stream.kind) != Temporality::Delta);
        }
        metrics
    }

    /// A collection, `scopes`, in the destination's temporality.
    pub fn convert(&mut self, scopes: Vec<ScopeMetrics>) -> Vec<ScopeMetrics> {
        let time = scopes
            .iter()
            .flat_map(|s| &s.metrics)
            .filter_map(|m| m.data.time())
            .max()
            .unwrap_or_else(SystemTime::now);
        for stream in self.scopes.iter_mut().flat_map(|s| &mut s.streams) {
            stream.begin(self.limit);
        }
        for ScopeMetrics { scope, metrics } in scopes {
            let i = match self.scopes.iter().position(|s| s.scope == scope) {
                Some(i) => i,
                None => {
                    self.scopes.push(Scope {
                        scope,
                        streams: Vec::new(),
                        deltas: Vec::new(),
                    });
                    self.scopes.len() - 1
                }
            };
            for metric in metrics {
                match self.preference.temporality(metric.kind) {
                    Temporality::Delta => self.scopes[i].deltas.push(metric),
                    Temporality::Cumulative => self.scopes[i].update(metric, self.limit),
                }
            }
        }
        self.scopes
            .iter_mut()
            .filter_map(|s| s.collect(time))
            .collect()
    }
}

impl Scope {
    fn update(&mut self, metric: Metric, limit: usize) {
        let Some(shape) = metric.data.shape() else {
            return;
        };
        let found = self.streams.iter().position(|s| s.is(&metric, shape));
        let i = found.unwrap_or_else(|| {
            self.streams.push(Stream {
                name: metric.name,
                description: metric.description,
                unit: metric.unit,
                kind: metric.kind,
                shape,
                monotonic: matches!(
                    metric.data,
                    Data::Sum {
                        monotonic: true,
                        ..
                    }
                ),
                series: FxHashMap::default(),
                previous: FxHashMap::default(),
                counted: 0,
            });
            self.streams.len() - 1
        });
        let stream = &mut self.streams[i];
        match metric.data {
            Data::Sum { points, .. } | Data::Gauge { points } => {
                for p in points {
                    stream.update(p.map(Value::Number), limit);
                }
            }
            Data::Histogram { points, .. } => {
                for p in points {
                    stream.update(p.map(Value::Histogram), limit);
                }
            }
        }
    }

    fn collect(&mut self, time: SystemTime) -> Option<ScopeMetrics> {
        let mut metrics: Vec<Metric> = self
            .streams
            .iter_mut()
            .filter_map(|s| s.collect(time))
            .collect();
        metrics.append(&mut self.deltas);
        (!metrics.is_empty()).then(|| ScopeMetrics {
            scope: self.scope.clone(),
            metrics,
        })
    }
}

impl Stream {
    /// Whether `metric`, its points of `shape`, is this stream's.
    fn is(&self, metric: &Metric, shape: Shape) -> bool {
        self.name == metric.name
            && self.unit == metric.unit
            && self.description == metric.description
            && self.kind == metric.kind
            && self.shape == shape
    }

    /// Moves an observable instrument's series to `previous`, which keeps
    /// those of the last collection and, up to `limit`, older ones.
    fn begin(&mut self, limit: usize) {
        if !self.kind.is_observable() {
            return;
        }
        let older = std::mem::replace(&mut self.previous, std::mem::take(&mut self.series));
        let mut kept: usize = self.previous.values().map(Vec::len).sum();
        for (hash, list) in older {
            let room = limit.saturating_sub(kept);
            if room == 0 {
                break;
            }
            let list: Vec<Series> = list.into_iter().take(room).collect();
            kept += list.len();
            self.previous.entry(hash).or_default().extend(list);
        }
        self.counted = 0;
    }

    /// Adds `p` to its series, the overflow series beyond the limit.
    fn update(&mut self, mut p: Point<Value>, limit: usize) {
        let kind = self.kind;
        let hash = attributes::hash(&p.attributes);
        if let Some(series) = self.find(hash, &p.attributes) {
            return series.update(kind, p);
        }
        let overflow = [KeyValue::new(OVERFLOW_ATTRIBUTE, true)];
        if !attributes::same(&overflow, &p.attributes) {
            if self.counted >= limit {
                let attrs = std::mem::replace(&mut p.attributes, overflow.to_vec());
                for e in &mut p.exemplars {
                    e.filtered_attributes.extend(attrs.iter().cloned());
                }
                return self.update(p, limit);
            }
            self.counted += 1;
        }
        let list = self.series.entry(hash).or_default();
        match take(&mut self.previous, hash, &p.attributes) {
            Some(mut series) => {
                series.update(kind, p);
                list.push(series);
            }
            None => list.push(Series {
                attributes: p.attributes,
                start: p.start,
                time: p.time,
                value: p.value,
                exemplars: p.exemplars,
            }),
        }
    }

    fn find(&mut self, hash: u64, attrs: &[KeyValue]) -> Option<&mut Series> {
        let list = self.series.get_mut(&hash)?;
        list.iter_mut()
            .find(|s| attributes::same(&s.attributes, attrs))
    }

    fn collect(&mut self, time: SystemTime) -> Option<Metric> {
        let data = match (self.shape, self.kind) {
            (Shape::Histogram, _) => Data::Histogram {
                temporality: Temporality::Cumulative,
                points: self.points(time, |v| match v {
                    Value::Histogram(h) => Some(h.clone()),
                    Value::Number(_) => None,
                }),
            },
            (_, InstrumentKind::Gauge | InstrumentKind::ObservableGauge) => Data::Gauge {
                points: self.points(time, Value::number),
            },
            _ => Data::Sum {
                monotonic: self.monotonic,
                temporality: Temporality::Cumulative,
                points: self.points(time, Value::number),
            },
        };
        (!data.is_empty()).then(|| Metric {
            name: self.name.clone(),
            description: self.description.clone(),
            unit: self.unit.clone(),
            kind: self.kind,
            data,
        })
    }

    /// A point at `time` per series to report.
    fn points<T>(
        &mut self,
        time: SystemTime,
        value: impl Fn(&Value) -> Option<T>,
    ) -> Vec<Point<T>> {
        let series = self.series.values_mut().flatten();
        series
            .filter_map(|s| {
                Some(Point {
                    value: value(&s.value)?,
                    attributes: s.attributes.clone(),
                    start: s.start,
                    time,
                    exemplars: std::mem::take(&mut s.exemplars),
                })
            })
            .collect()
    }
}

impl Series {
    /// Adds `p`; a gauge's replaces, as does an observable sum's starting
    /// after the last point.
    fn update(&mut self, kind: InstrumentKind, p: Point<Value>) {
        use InstrumentKind as K;
        let gauge = matches!(kind, K::Gauge | K::ObservableGauge);
        let restarted = matches!(kind, K::ObservableCounter | K::ObservableUpDownCounter)
            && p.start > self.time;
        self.time = p.time;
        self.exemplars.extend(p.exemplars);
        if restarted {
            self.start = p.start;
            self.value = p.value;
            return;
        }
        match (&mut self.value, p.value) {
            (Value::Number(total), Value::Number(v)) if !gauge => *total = add(*total, v),
            (Value::Histogram(total), Value::Histogram(h)) => merge(total, h),
            (value, v) => *value = v,
        }
    }
}

/// Removes the series of `attrs` from `map`.
fn take(map: &mut FxHashMap<u64, Vec<Series>>, hash: u64, attrs: &[KeyValue]) -> Option<Series> {
    let list = map.get_mut(&hash)?;
    let i = list
        .iter()
        .position(|s| attributes::same(&s.attributes, attrs))?;
    Some(list.swap_remove(i))
}

impl Value {
    fn number(&self) -> Option<NumberValue> {
        match self {
            Value::Number(v) => Some(*v),
            Value::Histogram(_) => None,
        }
    }
}

impl Data {
    fn is_empty(&self) -> bool {
        match self {
            Data::Sum { points, .. } | Data::Gauge { points } => points.is_empty(),
            Data::Histogram { points, .. } => points.is_empty(),
        }
    }

    /// When its points were collected.
    fn time(&self) -> Option<SystemTime> {
        match self {
            Data::Sum { points, .. } | Data::Gauge { points } => points.first().map(|p| p.time),
            Data::Histogram { points, .. } => points.first().map(|p| p.time),
        }
    }

    fn shape(&self) -> Option<Shape> {
        match self {
            Data::Sum { points, .. } | Data::Gauge { points } => points
                .first()
                .map(|p| Shape::Number(discriminant(&p.value))),
            Data::Histogram { .. } => Some(Shape::Histogram),
        }
    }
}

fn add(total: NumberValue, v: NumberValue) -> NumberValue {
    use NumberValue::*;
    match (total, v) {
        (I64(a), I64(b)) => I64(a.wrapping_add(b)),
        (U64(a), U64(b)) => U64(a.saturating_add(b)),
        (F64(a), F64(b)) => F64(a + b),
        (_, v) => v,
    }
}

fn merge(total: &mut HistogramValue, h: HistogramValue) {
    if total.boundaries != h.boundaries {
        *total = h;
        return;
    }
    for (c, n) in total.counts.iter_mut().zip(h.counts) {
        *c += n;
    }
    total.count += h.count;
    total.sum += h.sum;
    total.min = total.min.min(h.min);
    total.max = total.max.max(h.max);
}
