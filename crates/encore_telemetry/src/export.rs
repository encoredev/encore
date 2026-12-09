//! Exporters: where the pipeline worker hands batches of items, and the
//! meter provider its collections.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::otlp::collector::metrics::v1::ExportMetricsServiceRequest;
use crate::otlp::export::{
    self, destination_from_proto, Destination, DestinationError, ExportCounters, ExportStats,
    OtlpBatch, Signal,
};
use crate::otlp::logs::v1::LogRecord;
use crate::otlp::trace::v1::Span;
use encore_runtimecfg::pb;

use super::encode::{export_request, logs_export_request, Item};
use super::metrics::{MetricsConfig, TemporalityPreference};
use super::resource::Resource;

/// Receives batches of items from the pipeline worker. It owns their
/// queueing, delivery and drops: exporting never waits, and failures are
/// its own to log and count.
#[async_trait::async_trait]
pub trait Exporter: Send + Sync {
    /// Queues `items`, all recorded by the process `resource` describes.
    fn export(&self, resource: &Resource, items: Vec<Item>);

    /// Waits until what was exported is delivered or dropped.
    async fn flush(&self) {}

    /// Items dropped: not queued, or not delivered.
    fn dropped(&self) -> u64 {
        0
    }
}

/// Receives collections at each reader's interval and temporality.
/// Infallible from the provider's view, as [`Exporter`].
#[async_trait::async_trait]
pub trait MetricsExporter: Send + Sync {
    /// The temporalities collections are converted to, each once.
    fn temporalities(&self) -> Vec<TemporalityPreference> {
        vec![TemporalityPreference::Cumulative]
    }

    /// Each distinct temporality and export interval.
    fn readers(&self, config: &MetricsConfig) -> Vec<(TemporalityPreference, Duration)> {
        self.temporalities()
            .into_iter()
            .map(|t| (t, config.interval))
            .collect()
    }

    /// Queues a collection for the reader's destinations.
    fn export_reader(
        &self,
        temporality: TemporalityPreference,
        _: Duration,
        request: ExportMetricsServiceRequest,
    ) {
        self.export_metrics(temporality, request);
    }

    /// Queues a collection in `temporality` without waiting.
    fn export_metrics(
        &self,
        temporality: TemporalityPreference,
        request: ExportMetricsServiceRequest,
    );

    /// Waits until what was exported is delivered or dropped.
    async fn flush_metrics(&self) {}
}

/// How an [`OtlpExporter`] queues and retries for each destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportConfig {
    /// Attempts per batch before it is dropped.
    pub max_attempts: u32,
    /// The wait before the first retry; doubles per retry up to
    /// `max_backoff`, which also caps a wait the destination asks for.
    pub initial_backoff: Duration,
    pub max_backoff: Duration,
    /// How long one attempt may take.
    pub request_timeout: Duration,
    /// Items queued per destination; a batch that does not fit is dropped.
    pub queue_items: usize,
    /// How long a batch of spans and payload events may take from being
    /// queued to being delivered, retries included; what is undelivered
    /// then is dropped. Bounds [`Pipeline::shutdown`](crate::Pipeline::shutdown)
    /// against an unreachable destination. Metrics use
    /// [`export_timeout`](MetricsConfig::export_timeout) instead.
    pub deadline: Duration,
}

impl Default for ExportConfig {
    fn default() -> Self {
        ExportConfig {
            max_attempts: 5,
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(5),
            request_timeout: Duration::from_secs(10),
            queue_items: 32 * 1024,
            deadline: Duration::from_secs(30),
        }
    }
}

impl ExportConfig {
    /// Each destination's exporter: a batch is exported once its
    /// destination is free, merged with what queued meanwhile.
    fn otlp(&self, deadline: Duration) -> export::ExportConfig {
        export::ExportConfig {
            queue_items: self.queue_items,
            batch_items: 512,
            flush_interval: Duration::ZERO,
            timeout: self.request_timeout,
            retries: self.max_attempts.max(1) - 1,
            initial_backoff: self.initial_backoff,
            max_backoff: self.max_backoff,
            deadline: Some(deadline),
        }
    }
}

/// Why a destination of an [`OtlpExporter`] is unusable.
#[derive(Debug, thiserror::Error)]
pub enum NewExporterError {
    #[error("telemetry {0}")]
    Destination(#[from] DestinationError),
}

/// Sends every batch to each of its OTLP destinations: its spans as one
/// trace export request, its payload events as one logs export request.
/// Each destination has its own [`export::Exporter`]: exporting queues
/// without waiting, a full queue drops the batch, and a retryable failure
/// ([`ExportError::is_retryable`](crate::otlp::export::ExportError::is_retryable))
/// is retried with capped exponential backoff, or after the wait the
/// destination asks for; what is undelivered after `max_attempts`, or
/// [`deadline`](ExportConfig::deadline) after it was queued, is dropped and
/// counted. A slow or failing destination drops only its own
/// batches.
pub struct OtlpExporter {
    exporters: Vec<export::Exporter>,
    counters: Arc<ExportCounters>,
}

impl std::fmt::Debug for OtlpExporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OtlpExporter")
            .field("destinations", &self.exporters.len())
            .finish_non_exhaustive()
    }
}

impl OtlpExporter {
    /// Exporting to each of `destinations` from a task on `handle`.
    pub fn new(
        destinations: Vec<Arc<dyn Destination>>,
        config: ExportConfig,
        handle: &tokio::runtime::Handle,
    ) -> Self {
        let _entered = handle.enter();
        let counters = Arc::new(ExportCounters::default());
        let exporters = destinations
            .into_iter()
            .map(|d| export::Exporter::spawn(d, config.otlp(config.deadline), counters.clone()))
            .collect();
        OtlpExporter {
            exporters,
            counters,
        }
    }

    /// An exporter to the usable ones of `destinations`, a runtime
    /// config's traces destinations, their header values resolved here;
    /// `skipped` is told why each other one is unusable. None without a
    /// usable one. An OTLP/HTTP endpoint's path is used for spans; payload
    /// events then are not sent to it.
    pub fn from_proto(
        destinations: &[impl encore_runtimecfg::observability::OtlpConfig],
        config: ExportConfig,
        handle: &tokio::runtime::Handle,
        mut skipped: impl FnMut(NewExporterError),
    ) -> Option<Self> {
        let otlp: Vec<_> = destinations
            .iter()
            .filter(|d| !d.is_sampling_only())
            .filter_map(|d| {
                destination_from_proto(d, Signal::Traces)
                    .map_err(|err| skipped(err.into()))
                    .ok()
            })
            .collect();
        (!otlp.is_empty()).then(|| Self::new(otlp, config, handle))
    }

    /// Per destination, summed: exports that failed after retries plus
    /// batches its full queue rejected. Items dropped: `stats().dropped`.
    pub fn failed_exports(&self) -> u64 {
        let stats = self.counters.snapshot();
        stats.failures + stats.queue_full
    }

    /// What the destinations' exporters did, summed.
    pub fn stats(&self) -> ExportStats {
        self.counters.snapshot()
    }

    /// Queues `batch` for every destination.
    fn send(&self, batch: OtlpBatch) {
        if let Some((last, rest)) = self.exporters.split_last() {
            for exporter in rest {
                exporter.send(batch.clone());
            }
            last.send(batch);
        }
    }
}

#[async_trait::async_trait]
impl Exporter for OtlpExporter {
    fn export(&self, resource: &Resource, items: Vec<Item>) {
        let (spans, events): (Vec<Item>, Vec<Item>) =
            items.into_iter().partition(|i| i.span().is_some());
        let mut batch = OtlpBatch::default();
        if !spans.is_empty() {
            batch.traces = export_request(resource, spans);
        }
        if !events.is_empty() {
            batch.logs = logs_export_request(resource, events);
        }
        if batch.traces.resource_spans.is_empty() && batch.logs.resource_logs.is_empty() {
            return;
        }
        self.send(batch);
    }

    async fn flush(&self) {
        futures_util::future::join_all(self.exporters.iter().map(|e| e.flush())).await;
    }

    /// Per destination, summed.
    fn dropped(&self) -> u64 {
        self.counters.snapshot().dropped
    }
}

/// Sends each collection, as one metrics export request, to each of its
/// OTLP destinations in the temporality that destination takes: each is
/// its own reader. Each destination has its own [`export::Exporter`], as an
/// [`OtlpExporter`]'s, and drops what it has not delivered
/// [`export_timeout`](MetricsConfig::export_timeout) after it was queued,
/// retries included: a slow destination delays neither the others nor the
/// next collection.
pub struct OtlpMetricsExporter {
    exporters: Vec<((TemporalityPreference, Duration), export::Exporter)>,
    counters: Arc<ExportCounters>,
}

impl std::fmt::Debug for OtlpMetricsExporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OtlpMetricsExporter")
            .field("destinations", &self.exporters.len())
            .finish_non_exhaustive()
    }
}

impl OtlpMetricsExporter {
    /// Exporting to each of `destinations`, in its temporality, from a task
    /// on `handle`.
    pub fn new(
        destinations: Vec<(TemporalityPreference, Arc<dyn Destination>)>,
        metrics: &MetricsConfig,
        config: ExportConfig,
        handle: &tokio::runtime::Handle,
    ) -> Self {
        let _entered = handle.enter();
        let counters = Arc::new(ExportCounters::default());
        let otlp = config.otlp(metrics.export_timeout);
        let exporters = destinations
            .into_iter()
            .map(|(t, d)| {
                (
                    (t, metrics.interval),
                    export::Exporter::spawn(d, otlp, counters.clone()),
                )
            })
            .collect();
        OtlpMetricsExporter {
            exporters,
            counters,
        }
    }

    /// An exporter to the usable ones of `destinations`, a runtime config's
    /// metrics destinations, their header values resolved here, each in its
    /// temporality unless `metrics` overrides it; `skipped` is told why each
    /// other one is unusable. None without a usable one. An OTLP/HTTP
    /// endpoint's path is used for metrics.
    pub fn from_proto(
        destinations: &[pb::MetricsProvider],
        metrics: &MetricsConfig,
        config: ExportConfig,
        handle: &tokio::runtime::Handle,
        mut skipped: impl FnMut(NewExporterError),
    ) -> Option<Self> {
        let otlp: Vec<_> = destinations
            .iter()
            .filter_map(|d| {
                let otlp = destination_from_proto(d, Signal::Metrics).map_err(Into::into);
                Some((
                    (metrics.temporality(d), metrics.interval(d)),
                    otlp.map_err(&mut skipped).ok()?,
                ))
            })
            .collect();
        (!otlp.is_empty()).then(|| {
            let _entered = handle.enter();
            let counters = Arc::new(ExportCounters::default());
            let otlp_config = config.otlp(metrics.export_timeout);
            let exporters = otlp
                .into_iter()
                .map(|(reader, destination)| {
                    (
                        reader,
                        export::Exporter::spawn(destination, otlp_config, counters.clone()),
                    )
                })
                .collect();
            Self {
                exporters,
                counters,
            }
        })
    }

    /// What the destinations' exporters did, summed. Exports past
    /// `export_timeout` count as failures.
    pub fn stats(&self) -> ExportStats {
        self.counters.snapshot()
    }
}

#[async_trait::async_trait]
impl MetricsExporter for OtlpMetricsExporter {
    fn temporalities(&self) -> Vec<TemporalityPreference> {
        let mut temporalities: Vec<_> = Vec::new();
        for ((t, _), _) in &self.exporters {
            if !temporalities.contains(t) {
                temporalities.push(*t);
            }
        }
        temporalities
    }

    fn export_metrics(
        &self,
        temporality: TemporalityPreference,
        request: ExportMetricsServiceRequest,
    ) {
        let taking: Vec<_> = (self.exporters.iter())
            .filter(|((t, _), _)| *t == temporality)
            .map(|(_, e)| e)
            .collect();
        if let Some((last, rest)) = taking.split_last() {
            let batch = OtlpBatch::from(request);
            for exporter in rest {
                exporter.send(batch.clone());
            }
            last.send(batch);
        }
    }

    fn readers(&self, _: &MetricsConfig) -> Vec<(TemporalityPreference, Duration)> {
        let mut readers = Vec::new();
        for (reader, _) in &self.exporters {
            if !readers.contains(reader) {
                readers.push(*reader);
            }
        }
        readers
    }

    fn export_reader(
        &self,
        temporality: TemporalityPreference,
        interval: Duration,
        request: ExportMetricsServiceRequest,
    ) {
        let batch = OtlpBatch::from(request);
        for (_, exporter) in self
            .exporters
            .iter()
            .filter(|(reader, _)| *reader == (temporality, interval))
        {
            exporter.send(batch.clone());
        }
    }

    async fn flush_metrics(&self) {
        futures_util::future::join_all(self.exporters.iter().map(|(_, e)| e.flush())).await;
    }
}

/// Batch processor variables the pipeline ignores: each destination's
/// exporter times and runs its own deliveries.
const IGNORED_BATCH_ENV: &[&str] = &[
    "OTEL_BSP_EXPORT_TIMEOUT",
    "OTEL_BSP_MAX_CONCURRENT_EXPORTS",
    "OTEL_BLRP_EXPORT_TIMEOUT",
];

/// The set variables among `keys` that the pipeline ignores:
/// `OTEL_EXPORTER_*` but `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE`
/// (see [`MetricsConfig::with_env`](crate::MetricsConfig::with_env)),
/// `OTEL_SERVICE_NAME` and [`IGNORED_BATCH_ENV`]. Sorted.
pub fn ignored_otel_env(keys: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut ignored: Vec<String> = keys
        .into_iter()
        .filter(|k| {
            (k.starts_with("OTEL_EXPORTER_")
                && k != "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE")
                || k == "OTEL_SERVICE_NAME"
                || IGNORED_BATCH_ENV.contains(&k.as_str())
        })
        .collect();
    ignored.sort();
    ignored
}

/// Collects items and metrics export requests in memory, for tests.
#[derive(Debug, Clone, Default)]
pub struct CollectingExporter {
    items: Arc<Mutex<Vec<Item>>>,
    metrics: Arc<Mutex<Vec<ExportMetricsServiceRequest>>>,
}

impl CollectingExporter {
    pub fn push(&self, item: Item) {
        self.items.lock().unwrap().push(item);
    }

    /// Every collected item, in export order.
    pub fn items(&self) -> Vec<Item> {
        self.items.lock().unwrap().clone()
    }

    /// Removes and returns every collected item.
    pub fn drain(&self) -> Vec<Item> {
        std::mem::take(&mut *self.items.lock().unwrap())
    }

    /// Every span, in export order.
    pub fn spans(&self) -> Vec<Span> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .filter_map(|i| Some(i.span()?.span.clone()))
            .collect()
    }

    /// Every metrics export request, in export order.
    pub fn metrics(&self) -> Vec<ExportMetricsServiceRequest> {
        self.metrics.lock().unwrap().clone()
    }

    /// Every payload event, in export order.
    pub fn logs(&self) -> Vec<LogRecord> {
        self.items
            .lock()
            .unwrap()
            .iter()
            .filter_map(|i| Some(i.log()?.record.clone()))
            .collect()
    }
}

#[async_trait::async_trait]
impl Exporter for CollectingExporter {
    fn export(&self, _resource: &Resource, items: Vec<Item>) {
        self.items.lock().unwrap().extend(items);
    }
}

#[async_trait::async_trait]
impl MetricsExporter for CollectingExporter {
    fn export_metrics(&self, _: TemporalityPreference, request: ExportMetricsServiceRequest) {
        self.metrics.lock().unwrap().push(request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sampling_only_provider_needs_no_exporter() {
        let providers = [pb::TracingProvider {
            sampling_config: vec![pb::tracing_provider::SamplingConfig {
                rate: 0.25,
                scope: Some(pb::tracing_provider::sampling_config::Scope::Default(())),
            }],
            ..Default::default()
        }];
        let exporter = OtlpExporter::from_proto(
            &providers,
            ExportConfig::default(),
            &tokio::runtime::Handle::current(),
            |err| panic!("{err}"),
        );
        assert!(exporter.is_none());
    }

    /// Never answers.
    struct Hanging;

    #[async_trait::async_trait]
    impl Destination for Hanging {
        fn name(&self) -> &str {
            "hanging"
        }

        async fn export(&self, _batch: &mut OtlpBatch) -> Result<(), export::ExportError> {
            std::future::pending().await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_against_a_hanging_destination_ends_by_the_deadline() {
        use opentelemetry::trace::{Span as _, Tracer as _};
        let config = ExportConfig::default();
        let exporter = OtlpExporter::new(
            vec![Arc::new(Hanging)],
            config,
            &tokio::runtime::Handle::current(),
        );
        let p = crate::Pipeline::start(
            Resource::default(),
            Arc::new(exporter),
            &tokio::runtime::Handle::current(),
            crate::Limits::default(),
            1.0,
            crate::BatchConfig {
                max_batch_items: 1,
                ..crate::BatchConfig::default()
            },
            crate::BatchConfig::default(),
        );
        for _ in 0..3 {
            let mut span = p
                .tracer()
                .start_with_context("op", &opentelemetry::Context::new());
            span.end();
        }
        let start = tokio::time::Instant::now();
        p.shutdown().await;
        assert!(
            start.elapsed() <= config.deadline,
            "shutdown took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn ignored_otel_env_picks_exporter_service_name_and_export_tuning() {
        let keys = [
            "OTEL_SERVICE_NAME",
            "OTEL_RESOURCE_ATTRIBUTES",
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE",
            "OTEL_BSP_EXPORT_TIMEOUT",
            "OTEL_BSP_MAX_CONCURRENT_EXPORTS",
            "OTEL_BSP_MAX_QUEUE_SIZE",
            "OTEL_BLRP_EXPORT_TIMEOUT",
            "OTEL_BLRP_SCHEDULE_DELAY",
            "PATH",
        ]
        .map(String::from);
        assert_eq!(
            ignored_otel_env(keys),
            [
                "OTEL_BLRP_EXPORT_TIMEOUT",
                "OTEL_BSP_EXPORT_TIMEOUT",
                "OTEL_BSP_MAX_CONCURRENT_EXPORTS",
                "OTEL_EXPORTER_OTLP_ENDPOINT",
                "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
                "OTEL_SERVICE_NAME",
            ]
        );
    }
}
