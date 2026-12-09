//! Encore console writer, filtering, and trace correlation.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use encore_sdk_core::telemetry::opentelemetry::Context;
use encore_sdk_core::telemetry::opentelemetry::trace::TraceContextExt as _;
use encore_sdk_core::telemetry::semconv::attr::ENCORE_RUNTIME_TARGET;
use encore_telemetry::console::{ConsoleWriter, Delivery, Encoder, Record, Severity, TraceContext};

/// The logger of the runtime's own lines, as in every SDK.
const RUNTIME_LOGGER: &str = encore_sdk_core::log::RUNTIME_LOGGER;

/// How many lines wait for stderr before more are dropped.
const QUEUE_CAPACITY: usize = 10_000;

/// How long [`flush`] waits for queued lines.
const FLUSH: Duration = Duration::from_secs(1);

static WRITER: LazyLock<Arc<ConsoleWriter>> = LazyLock::new(|| {
    let encoder = Encoder::Json.with_env(|k| std::env::var(k).ok());
    // Pretty lines, for a process run by hand, keep order with other output.
    let delivery = match encoder {
        Encoder::Pretty => Delivery::Direct,
        _ => Delivery::Queued,
    };
    Arc::new(
        ConsoleWriter::new(encoder)
            .with_capacity(QUEUE_CAPACITY)
            .with_delivery(delivery)
            .with_context(console_context),
    )
});

/// Waits briefly for queued lines to be written.
pub(crate) fn flush() {
    WRITER.flush(FLUSH);
}

/// Whether `target` is the runtime's: in the `encore` crate or an
/// `encore_*` one.
fn is_runtime(target: &str) -> bool {
    let krate = target.split("::").next().unwrap_or_default();
    krate == "encore" || krate.starts_with("encore_")
}

/// Runtime scope naming and native trace correlation.
fn console_context(record: &mut Record) {
    if let Some(target) = record.scope.as_deref().filter(|target| is_runtime(target))
        && target != RUNTIME_LOGGER
    {
        record
            .attrs
            .insert(ENCORE_RUNTIME_TARGET.into(), target.into());
        record.scope = Some(RUNTIME_LOGGER.into());
    }
    in_current_span(record);
}

fn in_current_span(record: &mut Record) {
    if record.trace.is_some() {
        return;
    }
    let cx = Context::current();
    let span = cx.span();
    let sc = span.span_context();
    if sc.is_valid() {
        record.trace = Some(TraceContext {
            trace_id: sc.trace_id().to_bytes(),
            span_id: sc.span_id().to_bytes(),
            sampled: Some(sc.is_sampled()),
        });
    }
}

/// Console events share the runtime shutdown flush.
pub(crate) fn layer<
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
>() -> impl tracing_subscriber::Layer<S> {
    use tracing_subscriber::Layer as _;
    encore_telemetry::console::tracing::Layer::new(WRITER.clone()).with_filter(ConsoleFilter)
}

struct ConsoleFilter;

impl<S: tracing::Subscriber> tracing_subscriber::layer::Filter<S> for ConsoleFilter {
    fn enabled(
        &self,
        meta: &tracing::Metadata<'_>,
        _: &tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        meta.is_event() && (meta.target() == "log" || enabled(meta))
    }

    fn event_enabled(
        &self,
        event: &tracing::Event<'_>,
        _: &tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        use tracing_log::NormalizeEvent as _;
        if let Some(metadata) = event.normalized_metadata() {
            enabled(&metadata)
        } else {
            enabled(event.metadata())
        }
    }
}

fn enabled(meta: &tracing::Metadata<'_>) -> bool {
    let level = match *meta.level() {
        tracing::Level::ERROR => log::Level::Error,
        tracing::Level::WARN => log::Level::Warn,
        tracing::Level::INFO => log::Level::Info,
        tracing::Level::DEBUG => log::Level::Debug,
        tracing::Level::TRACE => log::Level::Trace,
    };
    enabled_log(
        &log::Metadata::builder()
            .target(meta.target())
            .level(level)
            .build(),
    )
}

fn enabled_log(meta: &log::Metadata<'_>) -> bool {
    meta.level() <= log::Level::Info || encore_sdk_core::log::runtime_enabled(meta)
}

pub(crate) fn logger() -> &'static dyn log::Log {
    static LOGGER: Logger = Logger;
    &LOGGER
}

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, meta: &log::Metadata<'_>) -> bool {
        enabled_log(meta)
    }

    fn log(&self, source: &log::Record<'_>) {
        if !self.enabled(source.metadata()) {
            return;
        }
        let mut record = Record {
            time: Some(std::time::SystemTime::now()),
            severity: Some(match source.level() {
                log::Level::Error => Severity::Error,
                log::Level::Warn => Severity::Warn,
                log::Level::Info => Severity::Info,
                log::Level::Debug => Severity::Debug,
                log::Level::Trace => Severity::Trace,
            }),
            body: Some(source.args().to_string()),
            scope: Some(source.target().to_owned()),
            ..Default::default()
        };
        struct Fields<'a>(&'a mut Record);
        impl<'kvs> log::kv::VisitSource<'kvs> for Fields<'_> {
            fn visit_pair(
                &mut self,
                key: log::kv::Key<'kvs>,
                value: log::kv::Value<'kvs>,
            ) -> Result<(), log::kv::Error> {
                let value = serde_json::to_value(value).map_err(log::kv::Error::boxed)?;
                self.0.attrs.insert(key.to_string(), value);
                Ok(())
            }
        }
        let _ = source.key_values().visit(&mut Fields(&mut record));
        for (key, value) in [
            ("code.file.path", source.file().map(Into::into)),
            ("code.line.number", source.line().map(Into::into)),
            ("code.namespace", source.module_path().map(Into::into)),
        ] {
            if let Some(value) = value {
                record.attrs.entry(key.into()).or_insert(value);
            }
        }
        WRITER.emit(record);
    }

    fn flush(&self) {
        flush();
    }
}
