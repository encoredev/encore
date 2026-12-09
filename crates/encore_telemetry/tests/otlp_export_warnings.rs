//! Export failure warnings, alone in their binary: a thread-local subscriber
//! misses events of callsites another thread registers first.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use encore_telemetry::otlp::export::{Batch, Destination, ExportConfig, ExportError, Exporter};

/// A number of items.
struct Items(usize);

impl Batch for Items {
    fn len(&self) -> usize {
        self.0
    }

    fn append(&mut self, other: Self) {
        self.0 += other.0;
    }
}

/// Fails every export.
struct Broken;

#[async_trait]
impl Destination<Items> for Broken {
    fn name(&self) -> &str {
        "broken"
    }

    async fn export(&self, _: &mut Items) -> Result<(), ExportError> {
        Err(ExportError::Custom("broken".into()))
    }
}

/// Counts warnings.
#[derive(Default)]
struct Warnings(AtomicU64);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() == tracing::Level::WARN {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn failure_warnings_are_rate_limited() {
    let warnings = Arc::new(Warnings::default());
    let _guard = tracing::subscriber::set_default(warnings.clone());
    let config = ExportConfig {
        flush_interval: Duration::from_secs(1),
        ..ExportConfig::default()
    };
    let exporter = Exporter::spawn(Arc::new(Broken), config, Arc::default());
    for _ in 0..8 {
        exporter.send(Items(1));
        exporter.flush().await;
    }
    assert_eq!(exporter.stats().failures, 8);
    // At 1, 2, 4 and 8 failures.
    assert_eq!(warnings.0.load(Ordering::Relaxed), 4);
}
