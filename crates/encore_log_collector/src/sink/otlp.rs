//! The OTLP sink: records exported to a telemetry destination.

use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use encore_telemetry::otlp::collector::logs::v1::ExportLogsServiceRequest;
use encore_telemetry::otlp::common::v1::{
    AnyValue, ArrayValue, InstrumentationScope, KeyValue, KeyValueList, any_value,
};
use encore_telemetry::otlp::export::{
    Destination, ExportConfig, ExportCounters, Exporter, OtlpBatch,
};
use encore_telemetry::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use encore_telemetry::otlp::resource::v1::Resource;
use encore_telemetry::semconv::attr::{SERVICE_INSTANCE_ID, SERVICE_NAME};
use serde_json::Value;

use super::Sink;
use crate::entry::Entry;

/// Exports records to one destination through an [`Exporter`], which
/// batches and retries; each record under a resource whose `service.name`
/// is its service and a scope that is its instrumentation scope. A flush
/// waits for what was written to be exported or dropped.
pub struct OtlpSink {
    name: String,
    exporter: Exporter,
    resource: Vec<KeyValue>,
    /// Records dropped so far, as reported to the collector.
    reported: u64,
}

impl OtlpSink {
    /// Sending to `destination` as `export` says. Must be called within a
    /// Tokio runtime.
    pub fn new(
        name: impl Into<String>,
        destination: Arc<dyn Destination>,
        export: ExportConfig,
    ) -> Self {
        OtlpSink {
            name: name.into(),
            exporter: Exporter::spawn(destination, export, Arc::new(ExportCounters::default())),
            resource: Vec::new(),
            reported: 0,
        }
    }

    /// Every resource also carries `attributes`.
    pub fn with_resource(mut self, attributes: Vec<KeyValue>) -> Self {
        self.resource = attributes;
        self
    }

    fn resource(&self, service: Option<&str>, instance: Option<&str>) -> Resource {
        let mut attributes: Vec<KeyValue> = service
            .map(|s| kv(SERVICE_NAME, string(s)))
            .into_iter()
            .collect();
        attributes.extend(
            self.resource
                .iter()
                .filter(|kv| {
                    kv.key != SERVICE_NAME && (kv.key != SERVICE_INSTANCE_ID || instance.is_none())
                })
                .cloned(),
        );
        if let Some(id) = instance {
            attributes.push(kv(SERVICE_INSTANCE_ID, string(id)));
        }
        Resource {
            attributes,
            ..Default::default()
        }
    }

    /// `entries` as one request, grouped by service and launch, then scope.
    fn request(&self, entries: &[Entry]) -> ExportLogsServiceRequest {
        type Identity<'a> = (Option<&'a str>, Option<&'a str>);
        let mut resource_logs: Vec<(Identity<'_>, ResourceLogs)> = Vec::new();
        for entry in entries {
            let service = entry.record.service.as_deref();
            let instance = entry.service_instance_id.as_deref();
            let identity = (service, instance);
            let scope = entry.record.scope.as_deref();
            let i = match resource_logs.iter().position(|(id, _)| *id == identity) {
                Some(i) => i,
                None => {
                    let rl = ResourceLogs {
                        resource: Some(self.resource(service, instance)),
                        ..Default::default()
                    };
                    resource_logs.push((identity, rl));
                    resource_logs.len() - 1
                }
            };
            let scopes = &mut resource_logs[i].1.scope_logs;
            let j = match scopes
                .iter()
                .position(|s| s.scope.as_ref().map(|s| s.name.as_str()) == scope)
            {
                Some(j) => j,
                None => {
                    scopes.push(ScopeLogs {
                        scope: scope.map(|name| InstrumentationScope {
                            name: name.to_owned(),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });
                    scopes.len() - 1
                }
            };
            scopes[j].log_records.push(log_record(entry));
        }
        ExportLogsServiceRequest {
            resource_logs: resource_logs.into_iter().map(|(_, rl)| rl).collect(),
        }
    }
}

#[async_trait]
impl Sink for OtlpSink {
    fn name(&self) -> &str {
        &self.name
    }

    async fn write(&mut self, entries: &[Entry]) -> u64 {
        let batch = OtlpBatch::from(self.request(entries));
        if self.exporter.send(batch) {
            return 0;
        }
        self.reported += entries.len() as u64;
        entries.len() as u64
    }

    /// Waits for the exporter; returns what it dropped since the last
    /// report.
    async fn flush(&mut self) -> u64 {
        self.exporter.flush().await;
        let dropped = self.exporter.stats().dropped;
        let new = dropped.saturating_sub(self.reported);
        self.reported = dropped;
        new
    }
}

/// `entry` as an OTLP log record: its time, its observed time, severity,
/// body (when present), attributes, and span. The service and scope are
/// the resource's and scope's.
pub fn log_record(entry: &Entry) -> LogRecord {
    let r = &entry.record;
    let attributes: Vec<KeyValue> = r.attrs.iter().map(|(k, v)| kv(k, any(v))).collect();
    LogRecord {
        time_unix_nano: r.time.map_or(0, nanos),
        observed_time_unix_nano: nanos(entry.observed),
        severity_number: r.severity.map_or(0, |s| i32::from(s.number())),
        severity_text: r.severity.map(|s| s.name().to_owned()).unwrap_or_default(),
        body: r.body.as_deref().map(string),
        attributes,
        // W3C trace flags: bit 0 is sampled.
        flags: r.trace.and_then(|t| t.sampled).map_or(0, u32::from),
        trace_id: r.trace.map(|t| t.trace_id.to_vec()).unwrap_or_default(),
        span_id: r.trace.map(|t| t.span_id.to_vec()).unwrap_or_default(),
        ..Default::default()
    }
}

fn nanos(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

fn kv(key: &str, value: AnyValue) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(value),
    }
}

fn string(s: &str) -> AnyValue {
    AnyValue {
        value: Some(any_value::Value::StringValue(s.to_owned())),
    }
}

/// A JSON value as an OTLP value; `null` as an empty one.
fn any(v: &Value) -> AnyValue {
    use any_value::Value as V;
    let value = match v {
        Value::Null => None,
        Value::Bool(b) => Some(V::BoolValue(*b)),
        Value::Number(n) => Some(match n.as_i64() {
            Some(i) => V::IntValue(i),
            None => V::DoubleValue(n.as_f64().unwrap_or(f64::NAN)),
        }),
        Value::String(s) => Some(V::StringValue(s.clone())),
        Value::Array(a) => Some(V::ArrayValue(ArrayValue {
            values: a.iter().map(any).collect(),
        })),
        Value::Object(o) => Some(V::KvlistValue(KeyValueList {
            values: o.iter().map(|(k, v)| kv(k, any(v))).collect(),
        })),
    };
    AnyValue { value }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use encore_log_files::Stream;
    use encore_telemetry::log_format::{Record, Severity, TraceContext};
    use std::time::Duration;

    use encore_telemetry::otlp::export::ExportError;
    use serde_json::json;

    use super::*;

    fn at(ms: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
    }

    #[test]
    fn converts_every_field() {
        let entry = Entry {
            record: Record {
                time: Some(at(1_000)),
                severity: Some(Severity::Error),
                body: Some("failed".into()),
                scope: Some("app".into()),
                service: Some("users".into()),
                trace: Some(TraceContext {
                    trace_id: [1; 16],
                    span_id: [2; 8],
                    sampled: Some(true),
                }),
                attrs: [
                    ("n".to_string(), json!(3)),
                    ("f".to_string(), json!(1.5)),
                    ("list".to_string(), json!([true, null])),
                    ("obj".to_string(), json!({"k": "v"})),
                ]
                .into(),
            },
            service_instance_id: None,
            stream: Stream::Stderr,
            observed: at(2_000),
            raw: None,
        };
        let r = log_record(&entry);
        assert_eq!(r.time_unix_nano, 1_000_000_000);
        assert_eq!(r.observed_time_unix_nano, 2_000_000_000);
        assert_eq!(r.severity_number, 17);
        assert_eq!(r.severity_text, "ERROR");
        assert_eq!(r.body, Some(string("failed")));
        assert_eq!(r.trace_id, vec![1; 16]);
        assert_eq!(r.span_id, vec![2; 8]);
        assert_eq!(r.flags, 1);
        use any_value::Value as V;
        let attrs: Vec<(&str, Option<&V>)> = r
            .attributes
            .iter()
            .map(|kv| (kv.key.as_str(), kv.value.as_ref().unwrap().value.as_ref()))
            .collect();
        assert_eq!(
            attrs,
            [
                ("f", Some(&V::DoubleValue(1.5))),
                (
                    "list",
                    Some(&V::ArrayValue(ArrayValue {
                        values: vec![
                            AnyValue {
                                value: Some(V::BoolValue(true))
                            },
                            AnyValue { value: None },
                        ]
                    }))
                ),
                ("n", Some(&V::IntValue(3))),
                (
                    "obj",
                    Some(&V::KvlistValue(KeyValueList {
                        values: vec![kv("k", string("v"))]
                    }))
                ),
            ]
        );
    }

    #[test]
    fn the_sampled_flag_is_the_trace_flags() {
        let span = r#""trace_id":"01010101010101010101010101010101","span_id":"0202020202020202""#;
        for (sampled, flags) in [
            (r#","sampled":true"#, 1),
            (r#","sampled":false"#, 0),
            ("", 0),
        ] {
            let line = format!(r#"{{{span}{sampled}}}"#);
            let entry = Entry::from_line("web", Stream::Stderr, at(5), line.as_bytes());
            assert_eq!(log_record(&entry).flags, flags, "{sampled}");
        }
    }

    #[test]
    fn a_raw_record_has_no_severity_or_span() {
        let entry = Entry::from_line("web", Stream::Stdout, at(5), b"hello");
        let r = log_record(&entry);
        assert_eq!(r.severity_number, 0);
        assert_eq!(r.severity_text, "");
        assert_eq!(r.time_unix_nano, 5_000_000);
        assert_eq!(r.body, Some(string("hello")));
        assert!(r.trace_id.is_empty() && r.span_id.is_empty());
        assert_eq!(r.flags, 0);
        assert!(r.attributes.is_empty());
    }

    #[derive(Default)]
    struct Collecting(Mutex<Vec<OtlpBatch>>);

    #[async_trait]
    impl Destination for Collecting {
        fn name(&self) -> &str {
            "collecting"
        }

        async fn export(&self, batch: &mut OtlpBatch) -> Result<(), ExportError> {
            self.0.lock().unwrap().push(std::mem::take(batch));
            Ok(())
        }
    }

    fn export(batch_items: usize) -> ExportConfig {
        ExportConfig {
            batch_items,
            flush_interval: Duration::from_secs(3600),
            ..ExportConfig::default()
        }
    }

    /// A resource's attributes, and its scopes with their record counts.
    type Shape = (Vec<String>, Vec<(String, usize)>);

    #[tokio::test]
    async fn groups_by_service_and_scope_under_the_resource_and_batches() {
        let dest = Arc::new(Collecting::default());
        let mut sink = OtlpSink::new("otlp", dest.clone(), export(3))
            .with_resource(vec![kv("deployment.id", string("d1"))]);
        let entries: Vec<Entry> = [("a", "x"), ("b", "x"), ("a", "y"), ("a", "x")]
            .into_iter()
            .map(|(unit, scope)| {
                let mut e = Entry::from_line(unit, Stream::Stdout, at(1), b"x");
                e.record.scope = Some(scope.into());
                e
            })
            .collect();
        for entry in &entries {
            assert_eq!(sink.write(std::slice::from_ref(entry)).await, 0);
        }
        assert_eq!(sink.flush().await, 0);

        let batches = dest.0.lock().unwrap();
        let shape: Vec<Vec<Shape>> = batches
            .iter()
            .map(|b| {
                b.logs
                    .resource_logs
                    .iter()
                    .map(|rl| {
                        let attrs = rl
                            .resource
                            .as_ref()
                            .unwrap()
                            .attributes
                            .iter()
                            .map(|kv| match &kv.value.as_ref().unwrap().value {
                                Some(any_value::Value::StringValue(s)) => {
                                    format!("{}={s}", kv.key)
                                }
                                _ => unreachable!(),
                            })
                            .collect();
                        let scopes = rl
                            .scope_logs
                            .iter()
                            .map(|s| (s.scope.clone().unwrap().name, s.log_records.len()))
                            .collect();
                        (attrs, scopes)
                    })
                    .collect()
            })
            .collect();
        let a = || vec!["service.name=a".to_string(), "deployment.id=d1".into()];
        let b = || vec!["service.name=b".to_string(), "deployment.id=d1".into()];
        assert_eq!(
            shape,
            [
                vec![
                    (a(), vec![("x".to_string(), 1), ("y".into(), 1)]),
                    (b(), vec![("x".to_string(), 1)]),
                ],
                vec![(a(), vec![("x".to_string(), 1)])],
            ],
            "exported at 3 records, the rest at the flush"
        );
    }

    struct Failing;

    #[async_trait]
    impl Destination for Failing {
        fn name(&self) -> &str {
            "failing"
        }

        async fn export(&self, _: &mut OtlpBatch) -> Result<(), ExportError> {
            Err(ExportError::Custom("down".into()))
        }
    }

    #[tokio::test]
    async fn a_flush_reports_failed_records_once() {
        let mut sink = OtlpSink::new("otlp", Arc::new(Failing), export(10));
        let entries: Vec<Entry> = (0..2)
            .map(|_| Entry::from_line("a", Stream::Stdout, at(1), b"x"))
            .collect();
        assert_eq!(sink.write(&entries).await, 0);
        assert_eq!(sink.flush().await, 2);
        assert_eq!(sink.flush().await, 0);
    }
}
