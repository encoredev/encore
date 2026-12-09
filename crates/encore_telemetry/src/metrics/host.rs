//! What host bridges back their language's OTel meter provider with.
//!
//! A host registers each instrument once, by an [`InstrumentDescriptor`]
//! in a meter's scope, and keeps the [`HostInstrument`] it gets. Each
//! measurement crosses once, with its attributes, encoded (see
//! [`Attributes::Encoded`]) or as values, and the span it was
//! taken in, for exemplars. Without a meter provider, instruments record
//! nothing at next to no cost.
//!
//! A host runs its observable instruments' callbacks in one collector it
//! sets, which a collection calls once, on a thread of its own, for every
//! observation. A collection waits at most [`COLLECT_TIMEOUT`] for it; one
//! not returning in time leaves that collection, and every other until it
//! returns, without the host's observations. So a host whose collector
//! needs a thread (an event loop, an interpreter lock) that a call into the
//! runtime blocks, at shutdown too, only loses those observations.

use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use opentelemetry::trace::SpanContext;
use opentelemetry::{InstrumentationScope, KeyValue};

use super::aggregate::{Aggregate, Number};
use super::attributes::DecodeError;
use super::{Aggregator, InstrumentKind, MeterProvider, NumberValue};

/// The numbers an instrument records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumberKind {
    I64,
    U64,
    F64,
}

impl NumberKind {
    pub(super) fn name(self) -> &'static str {
        match self {
            NumberKind::I64 => "i64",
            NumberKind::U64 => "u64",
            NumberKind::F64 => "f64",
        }
    }
}

/// An instrument a host registers.
#[derive(Debug, Clone, PartialEq)]
pub struct InstrumentDescriptor {
    pub kind: InstrumentKind,
    pub number: NumberKind,
    pub name: String,
    pub unit: String,
    pub description: String,
    /// Advisory explicit bucket boundaries, read for a histogram.
    pub boundaries: Option<Vec<f64>>,
}

/// A measurement's attributes.
#[derive(Debug, Clone, Copy)]
pub enum Attributes<'a> {
    /// The UTF-8 text of one JSON object, each member an attribute: a
    /// string a string, `true` and `false` a bool, an integer within `i64`
    /// an `i64`, any other number an `f64`, an array of one of those an
    /// array; `null`, an object, an empty or mixed array no attribute. A
    /// repeated key takes its last value; empty text is no attributes.
    /// Equal sets encoded to equal bytes find their series without parsing.
    Encoded(&'a [u8]),
    Values(&'a [KeyValue]),
}

impl Attributes<'_> {
    /// The attributes, encoded ones decoded.
    pub fn to_vec(&self) -> Result<Vec<KeyValue>, DecodeError> {
        match *self {
            Attributes::Encoded(encoded) => super::attributes::decode(encoded),
            Attributes::Values(values) => Ok(values.to_vec()),
        }
    }
}

/// Records a host's measurements into an aggregator.
pub(super) trait Record: std::fmt::Debug + Send + Sync {
    fn record(
        &self,
        value: NumberValue,
        attrs: Attributes<'_>,
        span: Option<&SpanContext>,
    ) -> Result<(), DecodeError>;
}

impl<A: Aggregate + std::fmt::Debug> Record for Aggregator<A> {
    fn record(
        &self,
        value: NumberValue,
        attrs: Attributes<'_>,
        span: Option<&SpanContext>,
    ) -> Result<(), DecodeError> {
        let Some(value) = A::Measurement::from_value(value) else {
            return Ok(());
        };
        match attrs {
            Attributes::Encoded(encoded) => self.measure_encoded(value, encoded, span),
            Attributes::Values(attrs) => {
                self.measure_in(value, attrs, span);
                Ok(())
            }
        }
    }
}

/// A host's handle to an instrument it registered. Cheap to clone.
#[derive(Debug, Clone)]
pub struct HostInstrument(Arc<HostInner>);

#[derive(Debug)]
struct HostInner {
    id: u32,
    /// What it was registered by.
    descriptor: InstrumentDescriptor,
    observable: bool,
    /// `None` for an instrument recording nothing.
    stream: Option<Arc<dyn Record>>,
    /// Warned about attributes that are not a JSON object.
    warned: AtomicBool,
}

impl HostInstrument {
    /// An instrument recording nothing.
    pub(crate) fn noop() -> Self {
        HostInstrument(Arc::new(HostInner {
            id: 0,
            descriptor: InstrumentDescriptor {
                kind: InstrumentKind::Counter,
                number: NumberKind::I64,
                name: String::new(),
                unit: String::new(),
                description: String::new(),
                boundaries: None,
            },
            observable: false,
            stream: None,
            warned: AtomicBool::new(false),
        }))
    }

    pub(super) fn new(id: u32, d: &InstrumentDescriptor, stream: Option<Arc<dyn Record>>) -> Self {
        HostInstrument(Arc::new(HostInner {
            id,
            descriptor: d.clone(),
            observable: d.kind.is_observable(),
            stream,
            warned: AtomicBool::new(false),
        }))
    }

    /// Identifies an observable instrument's observations.
    pub fn id(&self) -> u32 {
        self.0.id
    }

    pub(super) fn descriptor(&self) -> &InstrumentDescriptor {
        &self.0.descriptor
    }

    /// Records `value`, converted to the instrument's number type, with
    /// `attrs`, taken in `span`. A value the type cannot hold (negative,
    /// for `u64`) is dropped; encoded attributes that are not a JSON object
    /// drop the measurement, with a warning the first time. Does nothing
    /// for an observable instrument.
    #[inline]
    pub fn record(&self, value: NumberValue, attrs: Attributes<'_>, span: Option<&SpanContext>) {
        let inner = &*self.0;
        let Some(stream) = inner.stream.as_ref().filter(|_| !inner.observable) else {
            return;
        };
        if let Err(err) = stream.record(value, attrs, span) {
            inner.warn(&err);
        }
    }
}

impl HostInner {
    fn warn(&self, err: &DecodeError) {
        if !self.warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "metrics: instrument {:?} dropped a measurement: {err}",
                self.descriptor.name
            );
        }
    }
}

/// How long a collection waits for a host's observations.
pub const COLLECT_TIMEOUT: Duration = Duration::from_secs(1);

/// A host's observations at a collection.
#[derive(Debug, Default)]
pub struct Observations {
    items: Vec<Observation>,
    /// Encoded attributes, each observation's a range.
    encoded: Vec<u8>,
}

#[derive(Debug)]
struct Observation {
    instrument: u32,
    value: NumberValue,
    attrs: Observed,
}

#[derive(Debug)]
enum Observed {
    Encoded(Range<usize>),
    Values(Vec<KeyValue>),
}

impl Observations {
    /// Observes `value` with `attrs` for the observable instrument whose
    /// [`id`](HostInstrument::id) is `instrument`.
    pub fn observe(&mut self, instrument: u32, value: NumberValue, attrs: Attributes<'_>) {
        let attrs = match attrs {
            Attributes::Encoded(encoded) => {
                let start = self.encoded.len();
                self.encoded.extend_from_slice(encoded);
                Observed::Encoded(start..self.encoded.len())
            }
            Attributes::Values(values) => Observed::Values(values.to_vec()),
        };
        self.items.push(Observation {
            instrument,
            value,
            attrs,
        });
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Each observation: its instrument, value and attributes.
    pub(super) fn iter(&self) -> impl Iterator<Item = (u32, NumberValue, Attributes<'_>)> {
        self.items.iter().map(|o| {
            let attrs = match &o.attrs {
                Observed::Encoded(range) => Attributes::Encoded(&self.encoded[range.clone()]),
                Observed::Values(values) => Attributes::Values(values),
            };
            (o.instrument, o.value, attrs)
        })
    }
}

/// Why a host's collector was not set.
#[derive(Debug, thiserror::Error)]
pub enum SetCollectorError {
    /// One is: it stays, so its calls never overlap another's.
    #[error("the host's collector is already set")]
    AlreadySet,
    #[error("cannot start the host's collector: {0}")]
    Spawn(std::io::Error),
}

/// A host's collector, called on a thread of its own.
#[derive(Debug)]
pub(super) struct Collector {
    requests: mpsc::Sender<mpsc::SyncSender<Observations>>,
    /// A call has not returned.
    busy: Arc<AtomicBool>,
    timeout: Duration,
}

impl Collector {
    pub(super) fn spawn(
        collect: impl Fn(&mut Observations) + Send + 'static,
        timeout: Duration,
    ) -> std::io::Result<Self> {
        let (requests, calls) = mpsc::channel::<mpsc::SyncSender<Observations>>();
        let busy = Arc::new(AtomicBool::new(false));
        let done = busy.clone();
        std::thread::Builder::new()
            .name("metrics-host-collector".into())
            .spawn(move || {
                for reply in calls {
                    let mut observations = Observations::default();
                    if catch_unwind(AssertUnwindSafe(|| collect(&mut observations))).is_err() {
                        tracing::warn!("metrics: the host's collector panicked");
                    }
                    done.store(false, Ordering::Release);
                    _ = reply.send(observations);
                }
            })?;
        Ok(Collector {
            requests,
            busy,
            timeout,
        })
    }

    /// The host's observations; `None` while a previous call has not
    /// returned, or when this one does not in time.
    pub(super) fn observe(&self) -> Option<Observations> {
        if self.busy.swap(true, Ordering::Acquire) {
            tracing::warn!(
                "metrics: the host's collector has not returned since a previous collection; collecting without its observations"
            );
            return None;
        }
        let (reply, observations) = mpsc::sync_channel(1);
        if self.requests.send(reply).is_err() {
            return None;
        }
        match observations.recv_timeout(self.timeout) {
            Ok(observations) => Some(observations),
            Err(_) => {
                tracing::warn!(
                    "metrics: the host's collector did not return within {:?}; collecting without its observations",
                    self.timeout
                );
                None
            }
        }
    }
}

/// What a host bridge records through: the process's meter provider, or
/// none, when instruments record nothing. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct HostMeters(Option<MeterProvider>);

impl HostMeters {
    pub fn new(provider: Option<MeterProvider>) -> Self {
        HostMeters(provider)
    }

    /// Whether instruments record.
    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }

    /// The instrument `d` in the meter of `scope`.
    pub fn instrument(
        &self,
        scope: InstrumentationScope,
        d: &InstrumentDescriptor,
    ) -> HostInstrument {
        match &self.0 {
            Some(provider) => provider.host_instrument(scope, d),
            None => HostInstrument::noop(),
        }
    }

    /// Sets the host's collector, unless one is: at each collection, it
    /// runs every observable instrument's callbacks of the host and adds
    /// their observations. Called once per collection, on a thread of its
    /// own; see the [module](self) for how long a collection waits. Without
    /// a provider, does nothing.
    pub fn try_set_collector(
        &self,
        collect: impl Fn(&mut Observations) + Send + 'static,
    ) -> Result<(), SetCollectorError> {
        match &self.0 {
            Some(provider) => provider.set_host_collector(collect),
            None => Ok(()),
        }
    }

    /// [`Self::try_set_collector`], warning when not set.
    pub fn set_collector(&self, collect: impl Fn(&mut Observations) + Send + 'static) {
        if let Err(err) = self.try_set_collector(collect) {
            tracing::warn!("metrics: {err}");
        }
    }
}
