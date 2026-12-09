//! Encore telemetry: see CONTEXT.md and docs/adr.
//!
//! The [`Pipeline`] implements the OTel trace API
//! ([`opentelemetry::trace::TracerProvider`], with [`Tracer`] and
//! [`Span`]) and turns spans and payload events into OTLP items for an
//! [`Exporter`]. Rust keeps no per-span state: a [`Span`] holds its own.
//! Hosts start spans through [`Pipeline::scoped_tracer`], keep the
//! [`SpanStart`] it returns, and end them with one [`packed`] buffer; both
//! crossings carry the span's instrumentation scope. Log records never
//! enter the pipeline; the app prints them.
//!
//! The [`MeterProvider`] implements the OTel metrics API: it aggregates
//! measurements (see [`metrics`]) and exports collections to a
//! [`MetricsExporter`] on an interval.
//!
//! The SDK core re-exports this crate as `telemetry`; the gateway records
//! its edge spans with it.
//!
//! The crate also holds what the pipeline shares with Encore's other
//! telemetry readers and writers. Each part is behind a feature naming its
//! dependencies, so a consumer builds only what it uses:
//!
//! - [`semconv`], the semantic convention constants: always.
//! - [`propagation`], the propagation check's mark and verdicts: always.
//! - [`otlp`], OTLP messages, services, and neutral items: `otlp`; owned gRPC
//!   transport, `otlp::server`: `server`; delivery, `otlp::export`: `export`;
//!   destinations from a runtime config: `runtime-config`.
//! - [`log_format`], encoding and parsing log lines: `log-format`.
//! - [`console`], the writer the runtime prints log records with: `console`.
//! - Apply recording policy to telemetry copies: `redaction`.
//! - The trace and metrics pipeline: `pipeline`.

pub mod propagation;
pub mod scope;
pub mod semconv;

#[cfg(feature = "redaction")]
pub mod redaction;

#[cfg(feature = "otlp")]
pub mod otlp;

#[cfg(feature = "log-format")]
pub mod log_format;

#[cfg(feature = "console")]
pub mod console;

/// Items of the pipeline, built with the `pipeline` feature.
macro_rules! pipeline {
    ($($item:item)*) => {
        $(#[cfg(feature = "pipeline")] $item)*
    };
}

pipeline! {
    mod batch;
    pub mod context;
    pub mod encode;
    pub mod export;
    pub mod ids;
    pub mod limits;
    pub mod logs;
    pub mod metrics;
    pub mod packed;
    pub mod pipeline;
    pub mod resource;
    pub mod sampling;
    pub mod testing;

    pub use batch::BatchConfig;
    pub use context::SpanContextExt;
    pub use encode::{Item, LogItem, SpanItem};
    pub use export::{
        CollectingExporter, ExportConfig, Exporter, MetricsExporter, NewExporterError, OtlpExporter,
        OtlpMetricsExporter,
    };
    pub use ids::ParseIdError;
    pub use limits::Limits;
    pub use logs::{Body, LogRecord, TraceContext};
    pub use metrics::{MeterProvider, MetricsConfig};
    pub use opentelemetry;
    pub use opentelemetry::trace::{SpanContext, SpanId, TraceFlags, TraceId, TraceState};
    pub use packed::PackedError;
    pub use pipeline::{result_status, ContextAttributes, Pipeline, Span, SpanStart, Tracer};
    pub use resource::{Resource, ResourceConfig};
    pub use sampling::{HeadSampler, SamplerEnvError, TraceRoot};
}

#[cfg(all(test, feature = "pipeline"))]
mod tests;
