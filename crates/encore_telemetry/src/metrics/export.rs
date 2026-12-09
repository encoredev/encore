//! The collection loop: collecting on an interval and exporting.

use std::sync::Arc;
use std::time::Duration;

use encore_runtimecfg::pb;
use tokio_util::sync::CancellationToken;

use super::{Converter, MeterProvider, TemporalityPreference};
use crate::encode::metrics_export_request;
use crate::export::MetricsExporter;
use crate::resource::Resource;

/// How a [`MeterProvider`] collects and its destinations are exported to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricsConfig {
    /// Every destination's temporality, overriding its own.
    pub temporality: Option<TemporalityPreference>,
    /// Default interval for destinations without one.
    pub interval: Duration,
    /// An environment override applied to every destination.
    pub interval_override: Option<Duration>,
    /// How long an export may take to reach a destination, queueing and
    /// retries included, before that destination drops it; the last
    /// export's, at shutdown, too.
    pub export_timeout: Duration,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        MetricsConfig {
            temporality: None,
            interval: Duration::from_secs(60),
            interval_override: None,
            export_timeout: Duration::from_secs(30),
        }
    }
}

impl MetricsConfig {
    /// The destination's interval, unless overridden.
    pub fn interval(&self, destination: &pb::MetricsProvider) -> Duration {
        self.interval_override.unwrap_or_else(|| {
            destination
                .collection_interval
                .and_then(|d| Duration::try_from(d).ok())
                .filter(|d| !d.is_zero())
                .unwrap_or(self.interval)
        })
    }

    /// `destination`'s temporality, unless overridden; unset: cumulative.
    pub fn temporality(&self, destination: &pb::MetricsProvider) -> TemporalityPreference {
        use pb::metrics_provider::Temporality as T;
        self.temporality.unwrap_or(match destination.temporality() {
            T::Unspecified | T::Cumulative => TemporalityPreference::Cumulative,
            T::Delta => TemporalityPreference::Delta,
        })
    }

    /// Applies, read through `get`, `OTEL_METRIC_EXPORT_INTERVAL` and
    /// `OTEL_METRIC_EXPORT_TIMEOUT` (milliseconds) and
    /// `OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE` (`cumulative` or
    /// `delta`, in any case). Unparsable or zero values, and other
    /// preferences such as `lowmemory`, are ignored with a warning.
    pub fn with_env(mut self, get: impl Fn(&str) -> Option<String>) -> Self {
        let millis = |k: &str| {
            let value = get(k)?;
            let ms = value.trim().parse::<u64>().ok().filter(|ms| *ms > 0);
            if ms.is_none() {
                tracing::warn!("{k}={value:?} ignored: not a positive number of milliseconds");
            }
            Some(Duration::from_millis(ms?))
        };
        if let Some(interval) = millis("OTEL_METRIC_EXPORT_INTERVAL") {
            self.interval = interval;
            self.interval_override = Some(interval);
        }
        if let Some(timeout) = millis("OTEL_METRIC_EXPORT_TIMEOUT") {
            self.export_timeout = timeout;
        }
        const PREFERENCE: &str = "OTEL_EXPORTER_OTLP_METRICS_TEMPORALITY_PREFERENCE";
        if let Some(value) = get(PREFERENCE) {
            match value.trim().to_ascii_lowercase().as_str() {
                "cumulative" => self.temporality = Some(TemporalityPreference::Cumulative),
                "delta" => self.temporality = Some(TemporalityPreference::Delta),
                _ => tracing::warn!(
                    "{PREFERENCE}={value:?} ignored: only cumulative and delta are supported"
                ),
            }
        }
        self
    }
}

/// Collects at each reader's deadline and exports its accumulated measurements.
pub(super) async fn run(
    provider: MeterProvider,
    resource: Resource,
    exporter: Arc<dyn MetricsExporter>,
    config: MetricsConfig,
    shutdown: CancellationToken,
) {
    let start = tokio::time::Instant::now();
    let mut readers: Vec<_> = exporter
        .readers(&config)
        .into_iter()
        .map(|(temporality, interval)| Reader {
            temporality,
            interval,
            next: start + interval,
            converter: Converter::new(temporality),
        })
        .collect();
    loop {
        let Some(next) = readers.iter().map(|r| r.next).min() else {
            return;
        };
        let last = tokio::select! {
            biased;
            _ = shutdown.cancelled() => true,
            _ = tokio::time::sleep_until(next) => false,
        };
        let collecting = provider.clone();
        if let Ok(scopes) = tokio::task::spawn_blocking(move || collecting.collect()).await {
            let now = tokio::time::Instant::now();
            for reader in &mut readers {
                reader.converter.accumulate(scopes.clone());
                if last || reader.next <= now {
                    let converted = reader.converter.drain();
                    if !converted.is_empty() {
                        exporter.export_reader(
                            reader.temporality,
                            reader.interval,
                            metrics_export_request(&resource, converted),
                        );
                    }
                    reader.next = now + reader.interval;
                }
            }
        }
        if last {
            let timeout = config.export_timeout;
            if tokio::time::timeout(timeout, exporter.flush_metrics())
                .await
                .is_err()
            {
                tracing::warn!("metrics export timed out after {timeout:?}");
            }
            return;
        }
    }
}

struct Reader {
    temporality: TemporalityPreference,
    interval: Duration,
    next: tokio::time::Instant,
    converter: Converter,
}
