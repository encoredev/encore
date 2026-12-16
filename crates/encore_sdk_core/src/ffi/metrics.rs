//! Metrics: the host's OTel instruments, backed by the meter provider.
//!
//! The host registers each instrument once with
//! [`encore_metrics_instrument_new`] and records each measurement with one
//! call, its attributes encoded as a JSON object (the contract of
//! `telemetry::metrics::Attributes::Encoded`). Observable instruments' callbacks run
//! in one collector the host sets with [`encore_metrics_set_collector`],
//! which pushes every observation with `encore_metrics_observe_*`.
//! Without a meter provider (metrics not exported, tests) instruments
//! record nothing.

use std::ffi::{c_char, c_int, c_void};

use opentelemetry::InstrumentationScope;

use super::abi::*;
use crate::telemetry::context::CONTEXT_BYTES_LEN;
use crate::telemetry::metrics::{
    Attributes, HostInstrument, InstrumentDescriptor, InstrumentKind, NumberKind, NumberValue,
    Observations,
};
use crate::telemetry::{SpanContext, SpanContextExt};

/// Instrument kinds of [`EncoreInstrumentDesc::kind`].
pub const ENCORE_INSTRUMENT_COUNTER: u8 = 0;
pub const ENCORE_INSTRUMENT_UP_DOWN_COUNTER: u8 = 1;
pub const ENCORE_INSTRUMENT_HISTOGRAM: u8 = 2;
pub const ENCORE_INSTRUMENT_GAUGE: u8 = 3;
pub const ENCORE_INSTRUMENT_OBSERVABLE_COUNTER: u8 = 4;
pub const ENCORE_INSTRUMENT_OBSERVABLE_UP_DOWN_COUNTER: u8 = 5;
pub const ENCORE_INSTRUMENT_OBSERVABLE_GAUGE: u8 = 6;

/// Number types of [`EncoreInstrumentDesc::number`].
pub const ENCORE_NUMBER_I64: u8 = 0;
pub const ENCORE_NUMBER_U64: u8 = 1;
pub const ENCORE_NUMBER_F64: u8 = 2;

/// An instrument to register, in its meter's instrumentation scope.
/// Strings are UTF-8 `{ptr, len}`, empty for none.
#[repr(C)]
pub struct EncoreInstrumentDesc {
    pub scope_name: EncoreBytesRef,
    pub scope_version: EncoreBytesRef,
    pub scope_schema_url: EncoreBytesRef,
    /// The scope's attributes, encoded as a JSON object.
    pub scope_attrs: EncoreBytesRef,
    /// One of the `ENCORE_INSTRUMENT_*` constants.
    pub kind: u8,
    /// One of the `ENCORE_NUMBER_*` constants.
    pub number: u8,
    pub name: EncoreBytesRef,
    pub unit: EncoreBytesRef,
    pub description: EncoreBytesRef,
    /// A histogram's advisory explicit bucket boundaries,
    /// `boundaries_len` of them; NULL for none.
    pub boundaries: *const f64,
    pub boundaries_len: usize,
}

/// Opaque handle to a registered instrument. Safe to share across threads;
/// release with [`encore_metrics_instrument_free`].
pub struct EncoreInstrument {
    inner: HostInstrument,
}

/// Opaque accumulator of a collector's observations, valid for the
/// [`EncoreMetricsCollectFn`] call it is passed to.
pub struct EncoreObserver {
    observations: Observations,
}

/// The host's collector: runs every observable instrument's callbacks and
/// pushes each observation into `observer` with `encore_metrics_observe_*`.
/// Called once per collection, on a thread of the runtime's own, never
/// concurrently with itself. A collection waits for it at most
/// `ENCORE_METRICS_COLLECT_TIMEOUT_MS`, then goes on without its
/// observations, as do later ones until it returns.
pub type EncoreMetricsCollectFn =
    extern "C" fn(user_data: *mut c_void, observer: *mut EncoreObserver);

/// How long a collection waits for the host's collector.
pub const ENCORE_METRICS_COLLECT_TIMEOUT_MS: u64 = 1000;

const _: () = assert!(
    crate::telemetry::metrics::COLLECT_TIMEOUT.as_millis()
        == ENCORE_METRICS_COLLECT_TIMEOUT_MS as u128
);

/// 1 if the runtime exports metrics, 0 otherwise or for a NULL handle.
/// The result is fixed for the lifetime of the runtime.
///
/// # Safety
/// `rt` must be NULL or a valid runtime handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_metrics_enabled(rt: *mut EncoreRuntime) -> c_int {
    match rt.as_ref() {
        Some(rt) if rt.rt().host_meters().enabled() => 1,
        _ => 0,
    }
}

/// Registers the instrument `desc` and returns its handle, writing its id
/// (which its observations name) to `out_id`. An instrument identical to
/// one registered shares its aggregation; an invalid one (name, unit)
/// records nothing, as does every instrument when metrics are not
/// exported. Returns NULL on failure (`desc` malformed).
///
/// # Safety
/// `rt` must be a valid runtime handle. Each of `desc`'s byte refs must
/// point to its length's readable bytes (or be NULL with length 0), and
/// `boundaries` to `boundaries_len` doubles or be NULL. `out_id` must be
/// writable. `out_err` must be NULL or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_metrics_instrument_new(
    rt: *mut EncoreRuntime,
    desc: EncoreInstrumentDesc,
    out_id: *mut u32,
    out_err: *mut *mut c_char,
) -> *mut EncoreInstrument {
    let mut instrument = std::ptr::null_mut();
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        if out_id.is_null() {
            set_err(out_err, "encore: out_id must not be null");
            return ENCORE_ERR;
        }
        let (scope, d) = match descriptor(&desc) {
            Ok(parsed) => parsed,
            Err(msg) => {
                set_err(out_err, msg);
                return ENCORE_ERR;
            }
        };
        let inner = rt.rt().host_meters().instrument(scope, &d);
        *out_id = inner.id();
        instrument = Box::into_raw(Box::new(EncoreInstrument { inner }));
        ENCORE_OK
    });
    instrument
}

unsafe fn descriptor(
    desc: &EncoreInstrumentDesc,
) -> Result<(InstrumentationScope, InstrumentDescriptor), String> {
    let str = |r: &EncoreBytesRef, what: &str| {
        std::str::from_utf8(bytes(r.data, r.len))
            .map(str::to_owned)
            .map_err(|_| format!("encore: {what} is not valid UTF-8"))
    };
    let kind = match desc.kind {
        ENCORE_INSTRUMENT_COUNTER => InstrumentKind::Counter,
        ENCORE_INSTRUMENT_UP_DOWN_COUNTER => InstrumentKind::UpDownCounter,
        ENCORE_INSTRUMENT_HISTOGRAM => InstrumentKind::Histogram,
        ENCORE_INSTRUMENT_GAUGE => InstrumentKind::Gauge,
        ENCORE_INSTRUMENT_OBSERVABLE_COUNTER => InstrumentKind::ObservableCounter,
        ENCORE_INSTRUMENT_OBSERVABLE_UP_DOWN_COUNTER => InstrumentKind::ObservableUpDownCounter,
        ENCORE_INSTRUMENT_OBSERVABLE_GAUGE => InstrumentKind::ObservableGauge,
        other => return Err(format!("encore: unknown instrument kind {other}")),
    };
    let number = match desc.number {
        ENCORE_NUMBER_I64 => NumberKind::I64,
        ENCORE_NUMBER_U64 => NumberKind::U64,
        ENCORE_NUMBER_F64 => NumberKind::F64,
        other => return Err(format!("encore: unknown number type {other}")),
    };
    let scope_attrs = Attributes::Encoded(bytes(desc.scope_attrs.data, desc.scope_attrs.len))
        .to_vec()
        .map_err(|err| format!("encore: scope attributes: {err}"))?;
    let mut scope = InstrumentationScope::builder(str(&desc.scope_name, "scope name")?);
    let version = str(&desc.scope_version, "scope version")?;
    if !version.is_empty() {
        scope = scope.with_version(version);
    }
    let schema_url = str(&desc.scope_schema_url, "scope schema url")?;
    if !schema_url.is_empty() {
        scope = scope.with_schema_url(schema_url);
    }
    if !scope_attrs.is_empty() {
        scope = scope.with_attributes(scope_attrs);
    }
    let boundaries = (!desc.boundaries.is_null())
        .then(|| std::slice::from_raw_parts(desc.boundaries, desc.boundaries_len).to_vec());
    Ok((
        scope.build(),
        InstrumentDescriptor {
            kind,
            number,
            name: str(&desc.name, "instrument name")?,
            unit: str(&desc.unit, "unit")?,
            description: str(&desc.description, "description")?,
            boundaries,
        },
    ))
}

/// Releases an instrument. NULL is a no-op.
///
/// # Safety
/// `instrument` must be NULL or a handle from
/// [`encore_metrics_instrument_new`], not already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_metrics_instrument_free(instrument: *mut EncoreInstrument) {
    if !instrument.is_null() {
        drop(Box::from_raw(instrument));
    }
}

/// Records one measurement.
///
/// # Safety
/// `instrument` must be NULL or a live handle, `(attrs, attrs_len)` a
/// readable byte range, `span_ctx` NULL or 25 readable bytes.
unsafe fn record(
    instrument: *const EncoreInstrument,
    value: NumberValue,
    attrs: *const u8,
    attrs_len: usize,
    span_ctx: *const u8,
) {
    let Some(instrument) = instrument.as_ref() else {
        return;
    };
    let span = (!span_ctx.is_null())
        .then(|| SpanContext::from_bytes(std::slice::from_raw_parts(span_ctx, CONTEXT_BYTES_LEN)))
        .flatten();
    let attrs = Attributes::Encoded(bytes(attrs, attrs_len));
    _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        instrument.inner.record(value, attrs, span.as_ref())
    }));
}

/// Records `value` with the attributes `(attrs, attrs_len)`, a JSON object
/// (empty for none), taken in the span `span_ctx` (25 bytes: trace id,
/// span id, flags; or NULL), which a sampled span keeps as an exemplar.
/// Never fails: a measurement the instrument cannot take is dropped (a
/// negative one for an unsigned instrument, attributes that are not a JSON
/// object, any for an observable instrument). Safe from any thread.
///
/// # Safety
/// `instrument` must be NULL or a live handle from
/// [`encore_metrics_instrument_new`]. `(attrs, attrs_len)` must be a
/// readable byte range (NULL with length 0 for none); `span_ctx` NULL or
/// 25 readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_metrics_record_i64(
    instrument: *const EncoreInstrument,
    value: i64,
    attrs: *const u8,
    attrs_len: usize,
    span_ctx: *const u8,
) {
    record(
        instrument,
        NumberValue::I64(value),
        attrs,
        attrs_len,
        span_ctx,
    )
}

/// [`encore_metrics_record_i64`] for a `uint64_t`.
///
/// # Safety
/// As [`encore_metrics_record_i64`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_metrics_record_u64(
    instrument: *const EncoreInstrument,
    value: u64,
    attrs: *const u8,
    attrs_len: usize,
    span_ctx: *const u8,
) {
    record(
        instrument,
        NumberValue::U64(value),
        attrs,
        attrs_len,
        span_ctx,
    )
}

/// [`encore_metrics_record_i64`] for a `double`.
///
/// # Safety
/// As [`encore_metrics_record_i64`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_metrics_record_f64(
    instrument: *const EncoreInstrument,
    value: f64,
    attrs: *const u8,
    attrs_len: usize,
    span_ctx: *const u8,
) {
    record(
        instrument,
        NumberValue::F64(value),
        attrs,
        attrs_len,
        span_ctx,
    )
}

/// Sets the host's collector (see [`EncoreMetricsCollectFn`]) once: fails
/// when one is set, which stays. `user_data` is passed to it verbatim and
/// must stay valid while the runtime lives. Does nothing when metrics are
/// not exported.
///
/// # Safety
/// `rt` must be a valid runtime handle. `out_err` must be NULL or
/// writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_metrics_set_collector(
    rt: *mut EncoreRuntime,
    collect: EncoreMetricsCollectFn,
    user_data: *mut c_void,
    out_err: *mut *mut c_char,
) -> EncoreStatus {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let set = rt
            .rt()
            .host_meters()
            .try_set_collector(collector(collect, SendPtr(user_data)));
        match set {
            Ok(()) => ENCORE_OK,
            Err(err) => {
                set_err(out_err, err.to_string());
                ENCORE_ERR
            }
        }
    })
}

/// The host's collector `collect`, called with `user_data`.
fn collector(
    collect: EncoreMetricsCollectFn,
    user_data: SendPtr,
) -> impl Fn(&mut Observations) + Send + 'static {
    move |out| {
        let user_data = user_data;
        let mut observer = EncoreObserver {
            observations: std::mem::take(out),
        };
        collect(user_data.0, &mut observer);
        *out = observer.observations;
    }
}

/// Observes `value` with the attributes `(attrs, attrs_len)`, a JSON object
/// (empty for none), for the observable instrument `instrument_id`.
/// Observations for any other instrument are ignored.
///
/// # Safety
/// `observer` must be the pointer passed to the running collector.
/// `(attrs, attrs_len)` must be a readable byte range (NULL with length 0
/// for none).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_metrics_observe_i64(
    observer: *mut EncoreObserver,
    instrument_id: u32,
    value: i64,
    attrs: *const u8,
    attrs_len: usize,
) {
    observe(
        observer,
        instrument_id,
        NumberValue::I64(value),
        attrs,
        attrs_len,
    )
}

/// [`encore_metrics_observe_i64`] for a `uint64_t`.
///
/// # Safety
/// As [`encore_metrics_observe_i64`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_metrics_observe_u64(
    observer: *mut EncoreObserver,
    instrument_id: u32,
    value: u64,
    attrs: *const u8,
    attrs_len: usize,
) {
    observe(
        observer,
        instrument_id,
        NumberValue::U64(value),
        attrs,
        attrs_len,
    )
}

/// [`encore_metrics_observe_i64`] for a `double`.
///
/// # Safety
/// As [`encore_metrics_observe_i64`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_metrics_observe_f64(
    observer: *mut EncoreObserver,
    instrument_id: u32,
    value: f64,
    attrs: *const u8,
    attrs_len: usize,
) {
    observe(
        observer,
        instrument_id,
        NumberValue::F64(value),
        attrs,
        attrs_len,
    )
}

unsafe fn observe(
    observer: *mut EncoreObserver,
    instrument_id: u32,
    value: NumberValue,
    attrs: *const u8,
    attrs_len: usize,
) {
    if let Some(observer) = observer.as_mut() {
        let attrs = Attributes::Encoded(bytes(attrs, attrs_len));
        observer.observations.observe(instrument_id, value, attrs);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::telemetry::metrics::{Data, HostMeters};
    use crate::telemetry::testing::collect as collected;
    use crate::telemetry::{MeterProvider, SpanId, TraceFlags, TraceId};

    fn r(s: &[u8]) -> EncoreBytesRef {
        EncoreBytesRef {
            data: s.as_ptr(),
            len: s.len(),
        }
    }

    fn desc(kind: u8, number: u8, name: &'static [u8]) -> EncoreInstrumentDesc {
        EncoreInstrumentDesc {
            scope_name: r(b"go.opentelemetry.io/contrib"),
            scope_version: r(b"1.2.3"),
            scope_schema_url: r(b""),
            scope_attrs: r(br#"{"lib":"x"}"#),
            kind,
            number,
            name: r(name),
            unit: r(b"ms"),
            description: r(b""),
            boundaries: std::ptr::null(),
            boundaries_len: 0,
        }
    }

    fn provider() -> MeterProvider {
        MeterProvider::new()
    }

    fn instrument(provider: &MeterProvider, d: &EncoreInstrumentDesc) -> EncoreInstrument {
        let (scope, d) = unsafe { descriptor(d) }.unwrap();
        EncoreInstrument {
            inner: HostMeters::new(Some(provider.clone())).instrument(scope, &d),
        }
    }

    #[test]
    fn descriptors_name_kind_number_scope_and_boundaries() {
        let bounds = [1.0, 2.0];
        let d = EncoreInstrumentDesc {
            boundaries: bounds.as_ptr(),
            boundaries_len: 2,
            ..desc(ENCORE_INSTRUMENT_HISTOGRAM, ENCORE_NUMBER_F64, b"h")
        };
        let (scope, d) = unsafe { descriptor(&d) }.unwrap();
        assert_eq!(scope.name(), "go.opentelemetry.io/contrib");
        assert_eq!(scope.version(), Some("1.2.3"));
        assert_eq!(scope.schema_url(), None);
        assert_eq!(
            scope.attributes().cloned().collect::<Vec<_>>(),
            [opentelemetry::KeyValue::new("lib", "x")]
        );
        assert_eq!(
            d,
            InstrumentDescriptor {
                kind: InstrumentKind::Histogram,
                number: NumberKind::F64,
                name: "h".into(),
                unit: "ms".into(),
                description: String::new(),
                boundaries: Some(vec![1.0, 2.0]),
            }
        );
        let bad = desc(9, ENCORE_NUMBER_F64, b"h");
        assert!(unsafe { descriptor(&bad) }.is_err());
        let bad = desc(ENCORE_INSTRUMENT_GAUGE, 9, b"h");
        assert!(unsafe { descriptor(&bad) }.is_err());
    }

    #[test]
    fn records_with_encoded_attributes_and_a_span() {
        let provider = provider();
        let c = instrument(
            &provider,
            &desc(ENCORE_INSTRUMENT_COUNTER, ENCORE_NUMBER_U64, b"c"),
        );
        let attrs = br#"{"a":1}"#;
        let mut span = [0u8; CONTEXT_BYTES_LEN];
        span[15] = 1;
        span[23] = 2;
        span[24] = TraceFlags::SAMPLED.to_u8();
        unsafe {
            encore_metrics_record_u64(&c, 2, attrs.as_ptr(), attrs.len(), span.as_ptr());
            encore_metrics_record_i64(&c, -1, attrs.as_ptr(), attrs.len(), std::ptr::null());
            encore_metrics_record_f64(&c, 1.0, std::ptr::null(), 0, std::ptr::null());
            encore_metrics_record_u64(std::ptr::null(), 1, std::ptr::null(), 0, std::ptr::null());
        }
        let scopes = collected(&provider);
        let Data::Sum { points, .. } = &scopes[0].metrics[0].data else {
            panic!("not a sum");
        };
        let mut points: Vec<_> = points
            .iter()
            .map(|p| (p.attributes.clone(), p.value, p.exemplars.clone()))
            .collect();
        points.sort_by_key(|p| p.0.len());
        assert_eq!(points[0].1, NumberValue::U64(1));
        assert_eq!(points[1].0, [opentelemetry::KeyValue::new("a", 1)]);
        assert_eq!(points[1].1, NumberValue::U64(2));
        let e = &points[1].2[0];
        assert_eq!((e.trace_id, e.span_id), (TraceId::from(1), SpanId::from(2)));
    }

    extern "C" fn collect(user_data: *mut c_void, observer: *mut EncoreObserver) {
        let id = unsafe { *(user_data as *const u32) };
        let attrs = br#"{"cpu":0}"#;
        unsafe {
            encore_metrics_observe_f64(observer, id, 0.25, attrs.as_ptr(), attrs.len());
            encore_metrics_observe_i64(observer, id, 1, std::ptr::null(), 0);
        }
    }

    #[test]
    fn a_collector_observes_through_the_observer() {
        let provider = provider();
        let gauge = instrument(
            &provider,
            &desc(ENCORE_INSTRUMENT_OBSERVABLE_GAUGE, ENCORE_NUMBER_F64, b"g"),
        );
        let mut id = gauge.inner.id();
        HostMeters::new(Some(provider.clone())).set_collector(collector(
            collect,
            SendPtr(&mut id as *mut u32 as *mut c_void),
        ));
        let scopes = collected(&provider);
        let Data::Gauge { points } = &scopes[0].metrics[0].data else {
            panic!("not a gauge");
        };
        let mut values: Vec<_> = points
            .iter()
            .map(|p| (p.attributes.len(), p.value))
            .collect();
        values.sort_by_key(|v| v.0);
        assert_eq!(
            values,
            [(0, NumberValue::F64(1.0)), (1, NumberValue::F64(0.25))]
        );
    }

    /// Per measurement through the C ABI: a counter with three encoded
    /// attributes, with and without a span.
    #[test]
    #[ignore = "timing"]
    fn timing_record() {
        let provider = provider();
        let c = instrument(
            &provider,
            &desc(ENCORE_INSTRUMENT_COUNTER, ENCORE_NUMBER_U64, b"c"),
        );
        let attrs = br#"{"http.route":"/users/:id","http.request.method":"GET","http.response.status_code":200}"#;
        let mut span = [1u8; CONTEXT_BYTES_LEN];
        span[24] = 0;
        for (name, span) in [
            ("no span", std::ptr::null()),
            ("unsampled span", span.as_ptr()),
        ] {
            const N: u32 = 5_000_000;
            let start = Instant::now();
            for _ in 0..N {
                unsafe {
                    encore_metrics_record_u64(
                        &c,
                        std::hint::black_box(1),
                        std::hint::black_box(attrs.as_ptr()),
                        attrs.len(),
                        span,
                    )
                };
            }
            eprintln!("{name}: {:?}", start.elapsed() / N);
        }
    }
}
