//! A `tracing_subscriber` layer writing events through a [`ConsoleWriter`].
//!
//! An event is a record: the level as severity, the `message` field as body,
//! the other fields as attributes with their types, the target as scope, and the
//! layer's service. A `log` crate record bridged by `tracing-log` keeps its
//! own target and code location; its other `log.*` fields are dropped. Spans
//! are ignored. `encore.fields` carries a JSON object of dynamic attributes;
//! its values retain their JSON types.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;
use std::time::SystemTime;

use ::tracing::field::{Field, Visit};
use ::tracing::{Event, Level, Subscriber};
use serde_json::Value;
use tracing_subscriber::layer::Context;

use crate::console::{ConsoleWriter, Record, Severity};

/// Writes events through a [`ConsoleWriter`].
pub struct Layer {
    writer: Arc<ConsoleWriter>,
    service: Option<String>,
    scope: Option<&'static str>,
}

impl Layer {
    pub fn new(writer: Arc<ConsoleWriter>) -> Self {
        Layer {
            writer,
            service: None,
            scope: None,
        }
    }

    /// Overrides the logger (OTLP scope), retaining the original target.
    pub fn with_scope(mut self, scope: &'static str) -> Self {
        self.scope = Some(scope);
        self
    }

    /// Records carry `service`.
    pub fn with_service(mut self, service: impl Into<String>) -> Self {
        self.service = Some(service.into());
        self
    }
}

impl<S: Subscriber> tracing_subscriber::Layer<S> for Layer {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut record = record(event, SystemTime::now());
        record.service = self.service.clone();
        if let Some(scope) = self.scope
            && let Some(target) = record.scope.replace(scope.to_owned())
        {
            record.attrs.insert(
                crate::semconv::attr::ENCORE_RUNTIME_TARGET.into(),
                target.into(),
            );
        }
        if let Some(file) = event.metadata().file() {
            record
                .attrs
                .entry("code.file.path".into())
                .or_insert_with(|| file.into());
        }
        if let Some(line) = event.metadata().line() {
            record
                .attrs
                .entry("code.line.number".into())
                .or_insert_with(|| line.into());
        }

        self.writer.emit(record);
    }
}

/// `event` as a record made at `time`, without a service or automatic source
/// metadata. The console layer adds source metadata without replacing fields.
pub fn record(event: &Event<'_>, time: SystemTime) -> Record {
    let meta = event.metadata();
    let mut fields = Fields::default();
    event.record(&mut fields);
    Record {
        time: Some(time),
        severity: Some(severity(*meta.level())),
        body: fields.message,
        scope: Some(
            fields
                .log_target
                .unwrap_or_else(|| meta.target().to_owned()),
        ),
        attrs: fields.attrs,
        ..Default::default()
    }
}

fn severity(level: Level) -> Severity {
    match level {
        Level::TRACE => Severity::Trace,
        Level::DEBUG => Severity::Debug,
        Level::INFO => Severity::Info,
        Level::WARN => Severity::Warn,
        Level::ERROR => Severity::Error,
    }
}

/// An event's message and other fields. A `log` crate record's `log.*`
/// fields are dropped, except its target.
#[derive(Default)]
struct Fields {
    message: Option<String>,
    log_target: Option<String>,
    attrs: BTreeMap<String, Value>,
}

impl Fields {
    fn put(&mut self, field: &Field, value: Value) {
        match field.name() {
            "message" => {
                self.message = Some(match value {
                    Value::String(s) => s,
                    v => v.to_string(),
                });
            }
            "log.target" => self.log_target = value.as_str().map(str::to_owned),
            "log.file" => {
                self.attrs.insert("code.file.path".into(), value);
            }
            "log.line" => {
                self.attrs.insert("code.line.number".into(), value);
            }
            "encore.fields" => {
                if let Some(Value::Object(attrs)) =
                    value.as_str().and_then(|s| serde_json::from_str(s).ok())
                {
                    self.attrs.extend(attrs);
                } else {
                    self.attrs.insert(field.name().into(), value);
                }
            }
            name if name.starts_with("log.") => {}
            name => {
                self.attrs.insert(name.to_owned(), value);
            }
        }
    }
}

impl Visit for Fields {
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.put(field, value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.put(field, value.into());
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.put(field, value.into());
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.put(field, value.into());
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.put(field, value.into());
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        self.put(field, value.to_string().into());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.put(field, format!("{value:?}").into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::testing::Shared;
    use crate::console::{Delivery, Encoder};
    use tracing_subscriber::layer::SubscriberExt;

    fn lines(layer: impl FnOnce(Arc<ConsoleWriter>) -> Layer, f: impl FnOnce()) -> Vec<Value> {
        let out = Shared::default();
        let writer = Arc::new(
            ConsoleWriter::new(Encoder::Json)
                .with_output(out.clone())
                .with_delivery(Delivery::Direct),
        );
        let subscriber = tracing_subscriber::registry().with(layer(writer));
        ::tracing::subscriber::with_default(subscriber, f);
        out.lines()
    }

    #[test]
    fn an_event_is_a_record() {
        let lines = lines(
            |w| Layer::new(w).with_service("supervisor"),
            || {
                ::tracing::warn!(unit = "users", code = 3, ok = false, ratio = 0.5, err = %"boom", "exited");
            },
        );
        let [line] = lines.try_into().unwrap();
        assert_eq!(line["level"], "warn");
        assert_eq!(line["message"], "exited");
        assert_eq!(line["service.name"], "supervisor");
        assert_eq!(line["logger"], module_path!());
        assert_eq!(line["unit"], "users");
        assert_eq!(line["code"], 3);
        assert_eq!(line["ok"], false);
        assert_eq!(line["ratio"], 0.5);
        assert_eq!(line["err"], "boom");
    }

    #[test]
    fn locations_and_dynamic_json_fields_keep_their_types() {
        let lines = lines(Layer::new, || {
            ::tracing::info!(
                encore.fields = r#"{"n":3,"nested":{"ok":true},"items":[1,2]}"#,
                "dynamic"
            );
        });
        let line = &lines[0];
        assert_eq!(line["n"], 3);
        assert_eq!(line["nested"]["ok"], true);
        assert_eq!(line["items"], serde_json::json!([1, 2]));
        assert!(
            line["code.file.path"]
                .as_str()
                .unwrap()
                .ends_with("console/tracing.rs")
        );
        assert!(line["code.line.number"].as_u64().unwrap() > 0);
        assert!(line.get("encore.fields").is_none());
    }

    #[test]
    fn a_platform_scope_keeps_the_tracing_target() {
        let lines = lines(
            |w| Layer::new(w).with_scope(crate::scope::PLATFORM_GATEWAY),
            || {
                ::tracing::info!(target: "pingora", "bootstrap");
            },
        );
        assert_eq!(lines[0]["logger"], "encore.platform.gateway");
        assert_eq!(lines[0]["encore.runtime.target"], "pingora");
    }

    #[test]
    fn without_a_service_none_prints() {
        let lines = lines(Layer::new, || ::tracing::info!("hi"));
        assert!(lines[0].get("service.name").is_none(), "{}", lines[0]);
    }

    #[test]
    fn a_log_record_keeps_its_target() {
        let lines = lines(Layer::new, || {
            ::tracing::info!(
                log.target = "pingora_core::server",
                log.module_path = "pingora_core::server",
                log.line = 12u64,
                "bootstrap"
            )
        });
        let [line] = lines.try_into().unwrap();
        assert_eq!(line["logger"], "pingora_core::server");
        assert_eq!(line["message"], "bootstrap");
        assert!(line.get("log.line").is_none(), "{line}");
        assert_eq!(line["code.line.number"], 12);
        assert!(line.get("log.module_path").is_none(), "{line}");
    }
}
