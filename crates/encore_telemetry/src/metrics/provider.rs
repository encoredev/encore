//! The meter provider: the OTel metrics API over aggregators.

use std::any::Any;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use opentelemetry::metrics::{
    AsyncInstrument, AsyncInstrumentBuilder, Callback, Counter, Gauge, Histogram as ApiHistogram,
    HistogramBuilder, InstrumentBuilder, InstrumentProvider, Meter, ObservableCounter,
    ObservableGauge, ObservableUpDownCounter, SyncInstrument, UpDownCounter,
};
use opentelemetry::{InstrumentationScope, KeyValue};
use tokio_util::sync::CancellationToken;

use super::aggregate::{
    Aggregate, Histogram, HistogramConfig, LastValue, Number, PrecomputedSum, Sum, SumConfig,
    MAX_BOUNDARIES,
};
use super::export::{self, MetricsConfig};
use super::host::{
    Collector, HostInstrument, InstrumentDescriptor, NumberKind, Observations, Record,
    SetCollectorError, COLLECT_TIMEOUT,
};
use super::{Aggregator, Data, InstrumentKind as Kind, Metric, ScopeMetrics, Temporality};
use crate::export::MetricsExporter;
use crate::resource::Resource;

/// The OTel [`MeterProvider`](opentelemetry::metrics::MeterProvider): a
/// meter per instrumentation scope, its instruments aggregated in
/// [`Aggregator`]s, and observable instruments' callbacks run at each
/// [`collect`](Self::collect), which yields deltas: what was measured, and
/// the changes of observed totals, since the previous collection.
/// [`start`](Self::start)ed, it collects and exports on an interval until
/// [`shutdown`](Self::shutdown). Cheap to clone.
#[derive(Debug, Clone)]
pub struct MeterProvider {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    meters: Mutex<Vec<Arc<MeterState>>>,
    /// The app's declared metrics, applied to SDK meters.
    declared: Arc<Mutex<HashMap<String, Declared>>>,
    /// Host instruments' streams by id, observable ones only.
    host: Mutex<Vec<Option<Arc<dyn Record>>>>,
    /// Host instruments by scope and name.
    registered: Mutex<HashMap<(InstrumentationScope, String), Vec<HostInstrument>>>,
    collector: Mutex<Option<Arc<Collector>>>,
    shutdown: CancellationToken,
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl MeterProvider {
    pub fn new() -> Self {
        MeterProvider {
            inner: Arc::new(Inner {
                meters: Mutex::new(Vec::new()),
                declared: Arc::default(),
                host: Mutex::new(Vec::new()),
                registered: Mutex::default(),
                collector: Mutex::new(None),
                shutdown: CancellationToken::new(),
                worker: Mutex::new(None),
            }),
        }
    }

    /// Collects on `handle` and exports with each reader's interval and
    /// temporality under the process's `resource`.
    pub fn start(
        config: MetricsConfig,
        resource: Resource,
        exporter: Arc<dyn MetricsExporter>,
        handle: &tokio::runtime::Handle,
    ) -> Self {
        let provider = Self::new();
        let worker = handle.spawn(export::run(
            provider.clone(),
            resource,
            exporter,
            config,
            provider.inner.shutdown.clone(),
        ));
        *lock(&provider.inner.worker) = Some(worker);
        provider
    }

    /// Sets what the app declares of its metrics, by exported name: an
    /// instrument of an SDK meter takes its declaration's unit,
    /// description and histogram boundaries, keeping its own of those the
    /// declaration lacks. A metric bound by name elsewhere than where it is
    /// declared is registered so.
    pub fn declare(&self, declared: impl IntoIterator<Item = (String, Declared)>) {
        *lock(&self.inner.declared) = declared.into_iter().collect();
    }

    /// Stops the collection loop after a last collection and export, and
    /// waits for it. Later calls, and calls on a provider never started,
    /// return at once.
    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        let worker = lock(&self.inner.worker).take();
        if let Some(worker) = worker {
            _ = worker.await;
        }
    }

    /// Runs every observable instrument's callbacks, the host's collector
    /// too, then collects every instrument with points, by meter. Blocks
    /// while callbacks run, for the host's collector up to its timeout: not
    /// for an async worker.
    pub(crate) fn collect(&self) -> Vec<ScopeMetrics> {
        let meters = lock(&self.inner.meters).clone();
        for meter in &meters {
            meter.observe();
        }
        self.observe_host();
        let time = SystemTime::now();
        meters.iter().filter_map(|m| m.collect(time)).collect()
    }

    /// Sets the host's collector, unless one is.
    pub(crate) fn set_host_collector(
        &self,
        collect: impl Fn(&mut Observations) + Send + 'static,
    ) -> Result<(), SetCollectorError> {
        self.set_host_collector_within(collect, COLLECT_TIMEOUT)
    }

    /// Sets the host's collector, which collections wait `timeout` for,
    /// unless one is.
    pub(super) fn set_host_collector_within(
        &self,
        collect: impl Fn(&mut Observations) + Send + 'static,
        timeout: Duration,
    ) -> Result<(), SetCollectorError> {
        let mut set = lock(&self.inner.collector);
        if set.is_some() {
            return Err(SetCollectorError::AlreadySet);
        }
        let collector = Collector::spawn(collect, timeout).map_err(SetCollectorError::Spawn)?;
        *set = Some(Arc::new(collector));
        Ok(())
    }

    /// Records the host's observations into its observable instruments.
    fn observe_host(&self) {
        let collector = lock(&self.inner.collector).clone();
        let Some(observations) = collector.and_then(|c| c.observe()) else {
            return;
        };
        let streams = lock(&self.inner.host);
        let mut warned = false;
        for (id, value, attrs) in observations.iter() {
            let Some(Some(stream)) = streams.get(id as usize) else {
                continue;
            };
            if let Err(err) = stream.record(value, attrs, None)
                && !std::mem::replace(&mut warned, true) {
                    tracing::warn!("metrics: the host observed with invalid attributes: {err}");
                }
        }
    }

    /// A host's instrument `d` in the meter of `scope`: the one registered
    /// before by an equal descriptor, if any. Registrations identical to
    /// another, a Rust one too, share its aggregation; an invalid one
    /// records nothing, with a warning.
    pub(crate) fn host_instrument(
        &self,
        scope: InstrumentationScope,
        d: &InstrumentDescriptor,
    ) -> HostInstrument {
        let mut registered = lock(&self.inner.registered);
        let list = registered
            .entry((scope.clone(), d.name.clone()))
            .or_default();
        if let Some(instrument) = list.iter().find(|i| i.descriptor() == d) {
            return instrument.clone();
        }
        let stream = self.meter(scope).host(d);
        let mut host = lock(&self.inner.host);
        let id = u32::try_from(host.len()).unwrap_or(u32::MAX);
        host.push(stream.clone().filter(|_| d.kind.is_observable()));
        let instrument = HostInstrument::new(id, d, stream);
        list.push(instrument.clone());
        instrument
    }

    /// The aggregator of the `f64` observable counter `name`, registered
    /// in the meter of `scope`.
    pub(super) fn f64_observable_counter(
        &self,
        scope: InstrumentationScope,
        name: &str,
    ) -> Option<Arc<Aggregator<PrecomputedSum<f64>>>> {
        let meter = self.meter(scope);
        let instruments = lock(&meter.instruments);
        instruments
            .list
            .iter()
            .filter(|i| i.id.kind == Kind::ObservableCounter && i.id.name == name)
            .find_map(|i| i.any.clone().downcast().ok())
    }

    /// Host instruments registered.
    #[cfg(test)]
    pub(super) fn host_instruments(&self) -> usize {
        lock(&self.inner.host).len()
    }

    /// The meter of `scope`; equal scopes share one.
    fn meter(&self, scope: InstrumentationScope) -> Arc<MeterState> {
        let mut meters = lock(&self.inner.meters);
        match meters.iter().find(|m| m.scope == scope) {
            Some(meter) => meter.clone(),
            None => {
                let declared =
                    crate::scope::is_runtime(scope.name()).then(|| self.inner.declared.clone());
                let meter = Arc::new(MeterState {
                    declared,
                    scope,
                    instruments: Mutex::default(),
                    callbacks: Mutex::default(),
                });
                meters.push(meter.clone());
                meter
            }
        }
    }
}

impl Default for MeterProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl opentelemetry::metrics::MeterProvider for MeterProvider {
    /// Meters of equal scopes share their instruments.
    fn meter_with_scope(&self, scope: InstrumentationScope) -> Meter {
        Meter::new(self.meter(scope))
    }
}

/// A meter's instruments.
struct MeterState {
    scope: InstrumentationScope,
    /// The app's declared metrics, if this is an SDK meter.
    declared: Option<Arc<Mutex<HashMap<String, Declared>>>>,
    instruments: Mutex<Instruments>,
    /// Observable instruments' callbacks, each bound to its aggregator.
    callbacks: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
}

impl std::fmt::Debug for MeterState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MeterState")
            .field("scope", &self.scope)
            .field("instruments", &self.instruments)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
struct Instruments {
    list: Vec<Instrument>,
    /// Lowercase names warned about.
    warned: HashSet<String>,
}

#[derive(Debug)]
struct Instrument {
    id: Id,
    stream: Arc<dyn Stream>,
    /// `stream`, for an identical registration to share.
    any: Arc<dyn Any + Send + Sync>,
}

/// What identifies an instrument in its meter; names compare
/// case-insensitively.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Id {
    name: Cow<'static, str>,
    unit: Cow<'static, str>,
    description: Cow<'static, str>,
    kind: Kind,
    number: &'static str,
}

/// The [`Id`] of the instrument a builder describes.
macro_rules! id {
    ($meter:expr, $builder:expr, $number:ty, $kind:expr) => {
        $meter.declared_id(Id {
            name: $builder.name.clone(),
            unit: $builder.unit.clone().unwrap_or_default(),
            description: $builder.description.clone().unwrap_or_default(),
            kind: $kind,
            number: stringify!($number),
        })
    };
}

impl Id {
    fn same(&self, other: &Id) -> bool {
        self.name.eq_ignore_ascii_case(&other.name)
            && (&self.unit, &self.description, self.kind, self.number)
                == (&other.unit, &other.description, other.kind, other.number)
    }
}

/// What the app declares of a metric: what an instrument of its name takes
/// over its own.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Declared {
    pub unit: String,
    pub description: String,
    /// A histogram's boundaries; `None` for the defaults, or another kind.
    pub boundaries: Option<Vec<f64>>,
}

/// A name as the OpenTelemetry API specification allows: a letter, then up
/// to 254 letters, digits, `_`, `.`, `-` and `/`.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= 255
        && chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/'))
}

/// A unit as the OpenTelemetry API specification allows: up to 63 ASCII
/// characters.
fn valid_unit(unit: &str) -> bool {
    unit.len() <= 63 && unit.is_ascii()
}

impl MeterState {
    /// The SDK meter's declaration of `name`, if any.
    fn declared(&self, name: &str) -> Option<Declared> {
        lock(self.declared.as_ref()?).get(name).cloned()
    }

    /// `id`, with its declaration's unit and description, when declared.
    fn declared_id(&self, mut id: Id) -> Id {
        if let Some(declared) = self.declared(&id.name) {
            if !declared.unit.is_empty() {
                id.unit = declared.unit.into();
            }
            if !declared.description.is_empty() {
                id.description = declared.description.into();
            }
        }
        id
    }

    /// The aggregator of the instrument `id`, made by `make` unless an
    /// identical registration has made one. `None` for an invalid name or
    /// unit. Registrations differing from another of the same name in more
    /// than case are kept apart, with a warning.
    fn register<A: Aggregate>(
        &self,
        id: Id,
        make: impl FnOnce() -> Aggregator<A>,
    ) -> Option<Arc<Aggregator<A>>>
    where
        Aggregator<A>: Stream,
    {
        let mut instruments = lock(&self.instruments);
        if !valid_name(&id.name) || !valid_unit(&id.unit) {
            if instruments.warned.insert(id.name.to_lowercase()) {
                tracing::warn!(
                    "metrics: invalid instrument {:?} (unit {:?}) in meter {:?}; it records nothing",
                    id.name,
                    id.unit,
                    self.scope.name(),
                );
            }
            return None;
        }
        if let Some(existing) = instruments.list.iter().find(|i| i.id.same(&id))
            && let Ok(aggregator) = existing.any.clone().downcast::<Aggregator<A>>() {
                return Some(aggregator);
            }
        let conflict = instruments
            .list
            .iter()
            .find(|i| i.id.name.eq_ignore_ascii_case(&id.name))
            .map(|i| i.id.clone());
        if let Some(other) = conflict
            && instruments.warned.insert(id.name.to_lowercase()) {
                tracing::warn!(
                    "metrics: duplicate instrument registration in meter {:?}: {id:?} conflicts with {other:?}; both are exported",
                    self.scope.name(),
                );
            }
        let aggregator = Arc::new(make());
        instruments.list.push(Instrument {
            id,
            stream: aggregator.clone(),
            any: aggregator.clone(),
        });
        Some(aggregator)
    }

    /// A synchronous instrument recording into the aggregator of `id`, or
    /// recording nothing.
    fn sync<A: Aggregate>(
        &self,
        id: Id,
        make: impl FnOnce() -> Aggregator<A>,
    ) -> Arc<dyn SyncInstrument<A::Measurement> + Send + Sync>
    where
        Aggregator<A>: Stream + SyncInstrument<A::Measurement>,
    {
        match self.register(id, make) {
            Some(aggregator) => aggregator,
            None => Arc::new(Noop),
        }
    }

    /// Registers `callbacks` observing into the aggregator of `id`.
    fn observable<A: Aggregate>(
        &self,
        id: Id,
        callbacks: Vec<Callback<A::Measurement>>,
        make: impl FnOnce() -> Aggregator<A>,
    ) where
        Aggregator<A>: Stream,
    {
        let Some(aggregator) = self.register(id, make) else {
            return;
        };
        let mut registered = lock(&self.callbacks);
        for callback in callbacks {
            let aggregator = aggregator.clone();
            registered.push(Arc::new(move || callback(&Observer(&aggregator))));
        }
    }

    /// Runs the callbacks outside the lock, so they may register more.
    fn observe(&self) {
        let callbacks = lock(&self.callbacks).clone();
        for callback in callbacks {
            if catch_unwind(AssertUnwindSafe(|| callback())).is_err() {
                tracing::warn!(
                    "metrics: an observable instrument's callback panicked in meter {:?}",
                    self.scope.name()
                );
            }
        }
    }

    fn collect(&self, time: SystemTime) -> Option<ScopeMetrics> {
        let streams: Vec<(Id, Arc<dyn Stream>)> = lock(&self.instruments)
            .list
            .iter()
            .map(|i| (i.id.clone(), i.stream.clone()))
            .collect();
        let metrics: Vec<Metric> = streams
            .into_iter()
            .filter_map(|(id, stream)| {
                Some(Metric {
                    data: stream.data(time)?,
                    name: id.name,
                    description: id.description,
                    unit: id.unit,
                    kind: id.kind,
                })
            })
            .collect();
        (!metrics.is_empty()).then(|| ScopeMetrics {
            scope: self.scope.clone(),
            metrics,
        })
    }

    fn sum<N: Number>(&self, monotonic: bool) -> Aggregator<Sum<N>> {
        Aggregator::new(SumConfig { monotonic })
    }

    fn observed_sum<N: Number>(&self, monotonic: bool) -> Aggregator<PrecomputedSum<N>> {
        Aggregator::new(SumConfig { monotonic })
    }

    /// A histogram's aggregator, of its declaration's boundaries, else
    /// `boundaries`.
    fn histogram(&self, name: &str, boundaries: Option<&[f64]>) -> Aggregator<Histogram> {
        let declared = self.declared(name).and_then(|d| d.boundaries);
        let config = match declared.as_deref().or(boundaries) {
            None => HistogramConfig::default(),
            Some(b) => HistogramConfig::new(b).unwrap_or_else(|| {
                if b.len() > MAX_BOUNDARIES {
                    tracing::warn!(
                        "metrics: histogram {name:?} has {} boundaries, more than {MAX_BOUNDARIES}; using the defaults",
                        b.len()
                    );
                } else {
                    tracing::warn!(
                        "metrics: histogram {name:?} has invalid boundaries {b:?}; using the defaults",
                    );
                }
                HistogramConfig::default()
            }),
        };
        Aggregator::new(config)
    }

    fn gauge<N: Number>(&self) -> Aggregator<LastValue<N>> {
        Aggregator::new(())
    }

    /// The stream of a host's instrument `d`, `None` if invalid.
    fn host(&self, d: &InstrumentDescriptor) -> Option<Arc<dyn Record>> {
        let id = self.declared_id(Id {
            name: Cow::Owned(d.name.clone()),
            unit: Cow::Owned(d.unit.clone()),
            description: Cow::Owned(d.description.clone()),
            kind: d.kind,
            number: d.number.name(),
        });
        macro_rules! register {
            ($make:expr) => {
                self.register(id, || $make).map(|a| a as Arc<dyn Record>)
            };
        }
        macro_rules! by_number {
            ($make:ident $(, $arg:expr)*) => {
                match d.number {
                    NumberKind::I64 => register!(self.$make::<i64>($($arg),*)),
                    NumberKind::U64 => register!(self.$make::<u64>($($arg),*)),
                    NumberKind::F64 => register!(self.$make::<f64>($($arg),*)),
                }
            };
        }
        match d.kind {
            Kind::Counter => by_number!(sum, true),
            Kind::UpDownCounter => by_number!(sum, false),
            Kind::Gauge | Kind::ObservableGauge => by_number!(gauge),
            Kind::ObservableCounter => by_number!(observed_sum, true),
            Kind::ObservableUpDownCounter => by_number!(observed_sum, false),
            Kind::Histogram => register!(self.histogram(&d.name, d.boundaries.as_deref())),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// An instrument's points at a collection, `None` without any.
trait Stream: std::fmt::Debug + Send + Sync + 'static {
    fn data(&self, time: SystemTime) -> Option<Data>;
}

impl<N: Number> Stream for Aggregator<Sum<N>> {
    fn data(&self, time: SystemTime) -> Option<Data> {
        sum_data(self.config().monotonic, self.collect(time))
    }
}

impl<N: Number> Stream for Aggregator<PrecomputedSum<N>> {
    fn data(&self, time: SystemTime) -> Option<Data> {
        sum_data(self.config().monotonic, self.collect(time))
    }
}

fn sum_data<N: Number>(monotonic: bool, points: Vec<super::Point<N>>) -> Option<Data> {
    (!points.is_empty()).then(|| Data::Sum {
        monotonic,
        temporality: Temporality::Delta,
        points: points.into_iter().map(|p| p.map(N::value)).collect(),
    })
}

impl<N: Number> Stream for Aggregator<LastValue<N>> {
    fn data(&self, time: SystemTime) -> Option<Data> {
        let points = self.collect(time);
        (!points.is_empty()).then(|| Data::Gauge {
            points: points.into_iter().map(|p| p.map(N::value)).collect(),
        })
    }
}

impl Stream for Aggregator<Histogram> {
    fn data(&self, time: SystemTime) -> Option<Data> {
        let points = self.collect(time);
        (!points.is_empty()).then_some(Data::Histogram {
            temporality: Temporality::Delta,
            points,
        })
    }
}

impl<A: Aggregate> SyncInstrument<A::Measurement> for Aggregator<A> {
    fn measure(&self, m: A::Measurement, attrs: &[KeyValue]) {
        Aggregator::measure(self, m, attrs)
    }
}

/// A `u64` histogram, recording into an `f64` one.
#[derive(Debug)]
struct U64Histogram(Arc<Aggregator<Histogram>>);

impl SyncInstrument<u64> for U64Histogram {
    fn measure(&self, m: u64, attrs: &[KeyValue]) {
        self.0.measure(m as f64, attrs)
    }
}

/// What a callback observes into.
struct Observer<'a, A: Aggregate>(&'a Aggregator<A>);

impl<A: Aggregate> AsyncInstrument<A::Measurement> for Observer<'_, A> {
    fn observe(&self, m: A::Measurement, attrs: &[KeyValue]) {
        self.0.measure(m, attrs)
    }
}

/// An instrument that records nothing.
struct Noop;

impl<T> SyncInstrument<T> for Noop {
    fn measure(&self, _: T, _: &[KeyValue]) {}
}

impl InstrumentProvider for MeterState {
    fn u64_counter(&self, b: InstrumentBuilder<'_, Counter<u64>>) -> Counter<u64> {
        let id = id!(self, b, u64, Kind::Counter);
        Counter::new(self.sync(id, || self.sum::<u64>(true)))
    }

    fn f64_counter(&self, b: InstrumentBuilder<'_, Counter<f64>>) -> Counter<f64> {
        let id = id!(self, b, f64, Kind::Counter);
        Counter::new(self.sync(id, || self.sum::<f64>(true)))
    }

    fn u64_observable_counter(
        &self,
        b: AsyncInstrumentBuilder<'_, ObservableCounter<u64>, u64>,
    ) -> ObservableCounter<u64> {
        let id = id!(self, b, u64, Kind::ObservableCounter);
        self.observable(id, b.callbacks, || self.observed_sum::<u64>(true));
        ObservableCounter::new()
    }

    fn f64_observable_counter(
        &self,
        b: AsyncInstrumentBuilder<'_, ObservableCounter<f64>, f64>,
    ) -> ObservableCounter<f64> {
        let id = id!(self, b, f64, Kind::ObservableCounter);
        self.observable(id, b.callbacks, || self.observed_sum::<f64>(true));
        ObservableCounter::new()
    }

    fn i64_up_down_counter(
        &self,
        b: InstrumentBuilder<'_, UpDownCounter<i64>>,
    ) -> UpDownCounter<i64> {
        let id = id!(self, b, i64, Kind::UpDownCounter);
        UpDownCounter::new(self.sync(id, || self.sum::<i64>(false)))
    }

    fn f64_up_down_counter(
        &self,
        b: InstrumentBuilder<'_, UpDownCounter<f64>>,
    ) -> UpDownCounter<f64> {
        let id = id!(self, b, f64, Kind::UpDownCounter);
        UpDownCounter::new(self.sync(id, || self.sum::<f64>(false)))
    }

    fn i64_observable_up_down_counter(
        &self,
        b: AsyncInstrumentBuilder<'_, ObservableUpDownCounter<i64>, i64>,
    ) -> ObservableUpDownCounter<i64> {
        let kind = Kind::ObservableUpDownCounter;
        let id = id!(self, b, i64, kind);
        self.observable(id, b.callbacks, || self.observed_sum::<i64>(false));
        ObservableUpDownCounter::new()
    }

    fn f64_observable_up_down_counter(
        &self,
        b: AsyncInstrumentBuilder<'_, ObservableUpDownCounter<f64>, f64>,
    ) -> ObservableUpDownCounter<f64> {
        let kind = Kind::ObservableUpDownCounter;
        let id = id!(self, b, f64, kind);
        self.observable(id, b.callbacks, || self.observed_sum::<f64>(false));
        ObservableUpDownCounter::new()
    }

    fn u64_gauge(&self, b: InstrumentBuilder<'_, Gauge<u64>>) -> Gauge<u64> {
        let id = id!(self, b, u64, Kind::Gauge);
        Gauge::new(self.sync(id, || Aggregator::<LastValue<u64>>::new(())))
    }

    fn f64_gauge(&self, b: InstrumentBuilder<'_, Gauge<f64>>) -> Gauge<f64> {
        let id = id!(self, b, f64, Kind::Gauge);
        Gauge::new(self.sync(id, || Aggregator::<LastValue<f64>>::new(())))
    }

    fn i64_gauge(&self, b: InstrumentBuilder<'_, Gauge<i64>>) -> Gauge<i64> {
        let id = id!(self, b, i64, Kind::Gauge);
        Gauge::new(self.sync(id, || Aggregator::<LastValue<i64>>::new(())))
    }

    fn u64_observable_gauge(
        &self,
        b: AsyncInstrumentBuilder<'_, ObservableGauge<u64>, u64>,
    ) -> ObservableGauge<u64> {
        let id = id!(self, b, u64, Kind::ObservableGauge);
        let make = || Aggregator::<LastValue<u64>>::new(());
        self.observable(id, b.callbacks, make);
        ObservableGauge::new()
    }

    fn i64_observable_gauge(
        &self,
        b: AsyncInstrumentBuilder<'_, ObservableGauge<i64>, i64>,
    ) -> ObservableGauge<i64> {
        let id = id!(self, b, i64, Kind::ObservableGauge);
        let make = || Aggregator::<LastValue<i64>>::new(());
        self.observable(id, b.callbacks, make);
        ObservableGauge::new()
    }

    fn f64_observable_gauge(
        &self,
        b: AsyncInstrumentBuilder<'_, ObservableGauge<f64>, f64>,
    ) -> ObservableGauge<f64> {
        let id = id!(self, b, f64, Kind::ObservableGauge);
        let make = || Aggregator::<LastValue<f64>>::new(());
        self.observable(id, b.callbacks, make);
        ObservableGauge::new()
    }

    fn f64_histogram(&self, b: HistogramBuilder<'_, ApiHistogram<f64>>) -> ApiHistogram<f64> {
        let id = id!(self, b, f64, Kind::Histogram);
        ApiHistogram::new(self.sync(id, || self.histogram(&b.name, b.boundaries.as_deref())))
    }

    fn u64_histogram(&self, b: HistogramBuilder<'_, ApiHistogram<u64>>) -> ApiHistogram<u64> {
        let id = id!(self, b, u64, Kind::Histogram);
        match self.register(id, || self.histogram(&b.name, b.boundaries.as_deref())) {
            Some(aggregator) => ApiHistogram::new(Arc::new(U64Histogram(aggregator))),
            None => ApiHistogram::new(Arc::new(Noop)),
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn a_declared_metric_exports_its_declaration_over_its_instruments() {
        let provider = MeterProvider::new();
        provider.declare([
            (
                "latency".to_string(),
                Declared {
                    unit: "s".into(),
                    description: "As declared.".into(),
                    boundaries: Some(vec![1.0, 2.0]),
                },
            ),
            ("bare".to_string(), Declared::default()),
        ]);
        let meter = opentelemetry::metrics::MeterProvider::meter(&provider, "encore.sdk");
        meter
            .f64_histogram("latency")
            .with_unit("ms")
            .with_description("Its own.")
            .with_boundaries(vec![10.0])
            .build()
            .record(1.5, &[]);
        meter
            .u64_counter("bare")
            .with_unit("By")
            .with_description("Its own.")
            .build()
            .add(1, &[]);

        let scopes = provider.collect();
        let metric = |name: &str| {
            let metrics = scopes.iter().flat_map(|s| &s.metrics);
            let m = metrics.into_iter().find(|m| m.name == name).unwrap();
            (m.unit.to_string(), m.description.to_string(), &m.data)
        };
        let (unit, description, data) = metric("latency");
        assert_eq!((unit.as_str(), description.as_str()), ("s", "As declared."));
        let Data::Histogram { points, .. } = data else {
            panic!("not a histogram: {data:?}");
        };
        assert_eq!(&*points[0].value.boundaries, [1.0, 2.0]);
        let (unit, description, _) = metric("bare");
        assert_eq!(
            (unit.as_str(), description.as_str()),
            ("By", "Its own."),
            "what the declaration leaves out is the instrument's"
        );
    }

    #[test]
    fn declarations_leave_user_meters_alone() {
        let provider = MeterProvider::new();
        provider.declare([(
            "latency".into(),
            Declared {
                unit: "s".into(),
                ..Default::default()
            },
        )]);
        for (scope, unit) in [
            ("encore.sdk", "s"),
            ("encore.runtime", "s"),
            ("encore", "s"),
            ("app", "ms"),
        ] {
            let meter = opentelemetry::metrics::MeterProvider::meter(&provider, scope);
            meter
                .u64_histogram("latency")
                .with_unit("ms")
                .build()
                .record(1, &[]);
            let scopes = provider.collect();
            let [metrics] = scopes.as_slice() else {
                panic!("expected one meter, got {scopes:?}");
            };
            assert_eq!(metrics.scope.name(), scope);
            assert_eq!(metrics.metrics[0].unit, unit);
        }
    }

    #[test]
    fn a_histogram_of_too_many_boundaries_takes_the_defaults() {
        let provider = MeterProvider::new();
        let meter = opentelemetry::metrics::MeterProvider::meter(&provider, "lib");
        let most: Vec<f64> = (0..1000).map(f64::from).collect();
        let more: Vec<f64> = (0..1001).map(f64::from).collect();
        for (name, boundaries) in [("most", most.clone()), ("more", more)] {
            meter
                .f64_histogram(name)
                .with_boundaries(boundaries)
                .build()
                .record(1.0, &[]);
        }
        let scopes = provider.collect();
        let boundaries = |name: &str| {
            let metrics = scopes.iter().flat_map(|s| &s.metrics);
            let m = metrics.into_iter().find(|m| m.name == name).unwrap();
            let Data::Histogram { points, .. } = &m.data else {
                panic!("not a histogram: {m:?}");
            };
            points[0].value.boundaries.to_vec()
        };
        assert_eq!(boundaries("most"), most);
        assert_eq!(
            boundaries("more"),
            super::super::aggregate::DEFAULT_BOUNDARIES
        );
    }
}
