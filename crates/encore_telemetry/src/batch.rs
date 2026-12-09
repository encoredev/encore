//! Export batching between recording calls and the exporter.

use std::time::Duration;

/// A queue between recording calls and an export worker, and how the worker
/// groups items for the exporter, which queues and delivers them. Spans and
/// payload events each have one. [`Self::from_env`] applies the
/// OpenTelemetry batch span processor variables (`OTEL_BSP_MAX_QUEUE_SIZE`,
/// `OTEL_BSP_MAX_EXPORT_BATCH_SIZE` and `OTEL_BSP_SCHEDULE_DELAY`, in
/// milliseconds); [`Self::payloads_from_env`] the batch log record processor
/// ones (`OTEL_BLRP_*`) to the payload event queue, payload events being
/// OTel log records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchConfig {
    /// Items buffered ahead of the worker; more are dropped and counted.
    pub queue_capacity: usize,
    /// Items per export call.
    pub max_batch_items: usize,
    /// How long a batch waits for more items after its first.
    pub batch_timeout: Duration,
}

impl Default for BatchConfig {
    fn default() -> Self {
        BatchConfig {
            queue_capacity: 16 * 1024,
            max_batch_items: 512,
            batch_timeout: Duration::from_millis(200),
        }
    }
}

/// How long a batch waits for more items in an app under test: a test reads
/// what the app recorded for it back as soon as the app has settled, and
/// there is little to batch.
const PROMPT_BATCH_TIMEOUT: Duration = Duration::from_millis(20);

impl BatchConfig {
    /// The defaults of an app under test, where what is recorded is read
    /// back by the test that caused it: exported promptly, rather than held
    /// for a fuller batch.
    pub fn prompt() -> Self {
        BatchConfig {
            batch_timeout: PROMPT_BATCH_TIMEOUT,
            ..Self::default()
        }
    }

    /// The defaults with the `OTEL_BSP_*` environment overrides applied.
    pub fn from_env() -> Self {
        Self::default().with_env(|k| std::env::var(k).ok())
    }

    /// The payload event queue's defaults with the `OTEL_BLRP_*` environment
    /// overrides applied.
    pub fn payloads_from_env() -> Self {
        Self::default().with_payloads_env(|k| std::env::var(k).ok())
    }

    /// Applies `OTEL_BSP_*` values read through `get`; unparsable or zero
    /// values are ignored.
    pub fn with_env(self, get: impl Fn(&str) -> Option<String>) -> Self {
        self.with_prefix("OTEL_BSP_", &get)
    }

    /// Applies `OTEL_BLRP_*` values read through `get`; unparsable or zero
    /// values are ignored.
    pub fn with_payloads_env(self, get: impl Fn(&str) -> Option<String>) -> Self {
        self.with_prefix("OTEL_BLRP_", &get)
    }

    fn with_prefix(mut self, prefix: &str, get: &impl Fn(&str) -> Option<String>) -> Self {
        let var = |name: &str| num(get, &format!("{prefix}{name}"));
        if let Some(n) = var("MAX_QUEUE_SIZE") {
            self.queue_capacity = n as usize;
        }
        if let Some(n) = var("MAX_EXPORT_BATCH_SIZE") {
            self.max_batch_items = n as usize;
        }
        if let Some(ms) = var("SCHEDULE_DELAY") {
            self.batch_timeout = Duration::from_millis(ms);
        }
        self.max_batch_items = self.max_batch_items.min(self.queue_capacity).max(1);
        self
    }
}

fn num(get: &impl Fn(&str) -> Option<String>, key: &str) -> Option<u64> {
    get(key)?.trim().parse::<u64>().ok().filter(|n| *n > 0)
}
