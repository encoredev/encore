//! Metrics: measurements aggregated per instrument into series, one per
//! attribute set, and collected as points.
//!
//! The [`MeterProvider`] implements the OTel metrics API. Each instrument
//! records into an aggregator holding its series: sums, observed totals,
//! last values or histograms. Collecting yields a [`Point`] per series
//! measured since the previous collection, a delta, grouped into
//! [`ScopeMetrics`], which export puts in the [`Temporality`] a
//! destination's [`TemporalityPreference`] gives each instrument kind.
//!
//! Host bridges register and record instruments through [`HostMeters`].

mod aggregate;
mod aggregator;
mod attributes;
mod exemplar;
mod export;
mod host;
mod process;
mod provider;
mod temporality;

#[cfg(test)]
mod tests;

pub use aggregate::{HistogramValue, DURATION_BOUNDARIES, MAX_BOUNDARIES};
pub(crate) use aggregator::{Aggregator, CARDINALITY_LIMIT, OVERFLOW_ATTRIBUTE};
pub use attributes::DecodeError;
pub use exemplar::Exemplar;
pub use export::MetricsConfig;
pub use host::{
    Attributes, HostInstrument, HostMeters, InstrumentDescriptor, NumberKind, Observations,
    SetCollectorError, COLLECT_TIMEOUT,
};
pub use process::ProcessMetrics;
pub use provider::{Declared, MeterProvider};
pub(crate) use temporality::Converter;

use std::borrow::Cow;
use std::time::SystemTime;

use opentelemetry::{InstrumentationScope, KeyValue};

/// What points cover: a collection's are deltas.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Temporality {
    /// Everything since the series' start.
    Cumulative,
    /// Everything since the previous collection.
    Delta,
}

/// Which temporality each instrument kind is exported in, as the OTLP
/// exporter specification's temporality preferences have it. Gauges are
/// always cumulative: a synchronous one keeps reporting its last value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TemporalityPreference {
    /// Every instrument cumulative.
    #[default]
    Cumulative,
    /// Counters and histograms, observable counters too, delta; up-down
    /// counters cumulative.
    Delta,
}

impl TemporalityPreference {
    pub fn temporality(self, kind: InstrumentKind) -> Temporality {
        use InstrumentKind as K;
        match (self, kind) {
            (Self::Delta, K::Counter | K::ObservableCounter | K::Histogram) => Temporality::Delta,
            _ => Temporality::Cumulative,
        }
    }
}

/// One series' state at a collection.
#[derive(Debug, Clone, PartialEq)]
pub struct Point<T> {
    pub attributes: Vec<KeyValue>,
    pub start: SystemTime,
    pub time: SystemTime,
    pub value: T,
    /// Measurements taken in sampled spans, of those `value` holds.
    pub exemplars: Vec<Exemplar>,
}

impl<T> Point<T> {
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Point<U> {
        Point {
            attributes: self.attributes,
            start: self.start,
            time: self.time,
            value: f(self.value),
            exemplars: self.exemplars,
        }
    }
}

/// A sum's or gauge's value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumberValue {
    I64(i64),
    U64(u64),
    F64(f64),
}

/// A meter's instruments with points at a collection.
#[derive(Debug, Clone, PartialEq)]
pub struct ScopeMetrics {
    pub scope: InstrumentationScope,
    pub metrics: Vec<Metric>,
}

/// An instrument's points at a collection.
#[derive(Debug, Clone, PartialEq)]
pub struct Metric {
    pub name: Cow<'static, str>,
    pub description: Cow<'static, str>,
    pub unit: Cow<'static, str>,
    pub kind: InstrumentKind,
    pub data: Data,
}

/// An instrument's kind, as the OTel metrics API has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstrumentKind {
    Counter,
    UpDownCounter,
    Histogram,
    Gauge,
    ObservableCounter,
    ObservableUpDownCounter,
    ObservableGauge,
}

impl InstrumentKind {
    pub fn is_observable(self) -> bool {
        matches!(
            self,
            Self::ObservableCounter | Self::ObservableUpDownCounter | Self::ObservableGauge
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Data {
    /// Counters' and up-down counters', observable or not.
    Sum {
        monotonic: bool,
        temporality: Temporality,
        points: Vec<Point<NumberValue>>,
    },
    /// Gauges', observable or not.
    Gauge { points: Vec<Point<NumberValue>> },
    Histogram {
        temporality: Temporality,
        points: Vec<Point<HistogramValue>>,
    },
}
