//! Application-owned telemetry APIs.
//!
//! Use [`tracing`] to compose Encore's tracing layers, or [`log`] to install
//! Encore's direct logger for the standard log facade. These are separate
//! logging paths; choose one. The tracing bridge forwards `log` records to the
//! tracing subscriber; it does not forward tracing events to `log`.
//!
//! Metrics remain SDK-owned; pass [`crate::metrics::meter_provider`] directly
//! to instrumentation libraries. The SDK does not enable `tracing/log`.
//!
//! [`start`](crate::start) and [`run`](crate::run) register
//! [`tracer_provider`] and [`propagator`] as the OpenTelemetry global tracer
//! provider and propagator, so instrumentation written against the
//! OpenTelemetry API records into the app's traces. An app with its own
//! registers them after `start`, or opts out with
//! [`without_tracing`](crate::Builder::without_tracing). No other
//! OpenTelemetry global is registered.
//!
//! Entered tracing spans activate their OpenTelemetry context for Encore
//! resources and other OTel instrumentation, restoring the prior context on
//! exit. Use `tracing::Instrument` for futures; never hold an enter guard over
//! an await. Explicit tracing parents and `OpenTelemetrySpanExt::set_parent`
//! are supported. Native OTel contexts nested inside a tracing span take
//! precedence until detached.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::LazyLock;

use encore_sdk_core::reqctx as core_reqctx;
use encore_sdk_core::telemetry::opentelemetry::InstrumentationScope;
use encore_sdk_core::telemetry::opentelemetry::trace::TracerProvider as _;
use encore_sdk_core::telemetry::{Pipeline, SpanContext, SpanContextExt};

use crate::opentelemetry::Context;
use crate::opentelemetry::propagation::text_map_propagator::FieldIter;
use crate::opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
use crate::opentelemetry::trace::TraceContextExt as _;

pub mod http;
pub mod log;
pub mod tracing;

pub use encore_sdk_core::telemetry::Tracer;

/// Encore's tracer provider, an OpenTelemetry
/// [`TracerProvider`](crate::opentelemetry::trace::TracerProvider) recording
/// into the runtime's telemetry pipeline. Cheap to clone.
#[derive(Debug, Clone)]
pub struct TracerProvider(Pipeline);

impl crate::opentelemetry::trace::TracerProvider for TracerProvider {
    type Tracer = Tracer;

    fn tracer_with_scope(&self, scope: InstrumentationScope) -> Tracer {
        self.0.tracer_with_scope(scope)
    }
}

/// Encore's tracer provider.
pub fn tracer_provider() -> TracerProvider {
    TracerProvider(crate::runtime::core().telemetry().clone())
}

/// A [`Tracer`] recording into Encore's pipeline with instrumentation scope
/// `name`.
pub fn tracer(name: impl Into<Cow<'static, str>>) -> Tracer {
    tracer_provider().tracer_with_scope(InstrumentationScope::builder(name).build())
}

/// Parses a W3C `traceparent` header value and an optional `tracestate` into
/// a remote span context. `None` for malformed input.
pub fn parse_traceparent(traceparent: &str, tracestate: Option<&str>) -> Option<SpanContext> {
    SpanContext::parse_traceparent(traceparent, tracestate)
}

const TRACEPARENT: &str = "traceparent";
const TRACESTATE: &str = "tracestate";

/// Encore's OpenTelemetry [`TextMapPropagator`]. It carries W3C Trace
/// Context, and on extraction also reads the
/// [Request Context](crate::reqctx) fields the carrier holds. Each replaces
/// the value the context had for that field; the fields the context has and
/// the carrier does not hold are kept.
///
/// It injects only the W3C Trace Context, so a request to a third party
/// never carries Request Context fields; [`clients`](crate::clients)
/// send those to the app's own services.
#[derive(Debug, Clone, Copy, Default)]
pub struct Propagator {
    _private: (),
}

/// Encore's text map propagator. [`start`](crate::start) and
/// [`run`](crate::run) register it as the OpenTelemetry global unless tracing
/// is opted out of.
pub fn propagator() -> Propagator {
    Propagator::default()
}

impl TextMapPropagator for Propagator {
    fn inject_context(&self, cx: &Context, injector: &mut dyn Injector) {
        let span = cx.span();
        let sc = span.span_context();
        if !sc.is_valid() {
            return;
        }
        injector.set(TRACEPARENT, sc.to_traceparent());
        let state = sc.trace_state().header();
        if !state.is_empty() {
            injector.set(TRACESTATE, state);
        }
    }

    fn extract_with_context(&self, cx: &Context, extractor: &dyn Extractor) -> Context {
        let mut cx = cx.clone();
        if let Some(remote) = extractor
            .get(TRACEPARENT)
            .and_then(|tp| SpanContext::parse_traceparent(tp, extractor.get(TRACESTATE)))
        {
            cx = cx.with_remote_span_context(remote);
        }
        // The first value of each key named for a valid field, as
        // `reqctx::extract` reads headers.
        let mut fields = BTreeMap::new();
        for key in extractor.keys() {
            let name = key.to_ascii_lowercase();
            let Some(field) = name.strip_prefix(core_reqctx::HEADER_PREFIX) else {
                continue;
            };
            if !core_reqctx::valid_name(field) || fields.contains_key(field) {
                continue;
            }
            if let Some(value) = extractor.get(key) {
                fields.insert(field.to_string(), value.to_string());
            }
        }
        core_reqctx::Values::from_map(fields).over(&cx)
    }

    fn fields(&self) -> FieldIter<'_> {
        static FIELDS: LazyLock<[String; 2]> =
            LazyLock::new(|| [TRACEPARENT.to_string(), TRACESTATE.to_string()]);
        FieldIter::new(FIELDS.as_slice())
    }
}
