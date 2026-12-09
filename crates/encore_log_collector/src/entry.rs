//! Log records as collected.

use std::time::SystemTime;

use encore_log_files::Stream;
use encore_telemetry::log_format::{Parsed, Record};

/// A log record on its way to the sinks.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Its `time` is always set.
    pub record: Record,
    /// From the process log header, not the record payload.
    pub service_instance_id: Option<Box<str>>,
    /// The stream the record was printed on, which the console sink prints
    /// it on again.
    pub stream: Stream,
    /// When the collector got the record: a line's CRI read time, an
    /// in-process record's receipt.
    pub observed: SystemTime,
    /// The line as printed, for a line that is not a JSON object, as UTF-8
    /// with invalid bytes replaced. `None` for others.
    pub raw: Option<Box<str>>,
}

impl Entry {
    /// The line `content` that `unit` printed on `stream`, read at `time`:
    /// [parsed](encore_telemetry::log_format::parse), labeled with `unit` as its
    /// service. A record without a time takes `time`; one from a line that
    /// is not a JSON object keeps the line as [`raw`](Self::raw).
    pub fn from_line(unit: &str, stream: Stream, time: SystemTime, content: &[u8]) -> Self {
        let (mut record, raw) = match encore_telemetry::log_format::parse(content) {
            Parsed::Json(record) => (record, None),
            Parsed::Raw(record) => (record, Some(String::from_utf8_lossy(content).into())),
        };
        record.time = record.time.or(Some(time));
        record.service = Some(unit.to_owned());
        Entry {
            record,
            service_instance_id: None,
            stream,
            observed: time,
            raw,
        }
    }

    /// A record handed over in process, received at `now`,
    /// [resolved](Record::resolve) as its line would read. On stderr, where
    /// the console writer prints.
    pub fn in_process(record: Record, now: SystemTime) -> Self {
        let mut record = record.resolve();
        record.time = record.time.or(Some(now));
        Entry {
            record,
            service_instance_id: None,
            stream: Stream::Stderr,
            observed: now,
            raw: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use encore_telemetry::log_format::{Encoder, Severity, TraceContext};
    use serde_json::json;

    use super::*;

    fn at(ms: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(ms)
    }

    #[test]
    fn an_encoded_line_keeps_its_time_and_takes_the_unit() {
        let record = Record {
            time: Some(at(1_000)),
            severity: Some(Severity::Warn),
            body: Some("slow".into()),
            service: Some("other".into()),
            trace: Some(TraceContext {
                trace_id: [1; 16],
                span_id: [2; 8],
                sampled: None,
            }),
            attrs: [("n".to_string(), json!(3))].into(),
            ..Default::default()
        };
        let line = Encoder::Json.encode(&record).unwrap();
        let entry = Entry::from_line("users", Stream::Stderr, at(5_000), &line);
        assert_eq!(
            entry,
            Entry {
                record: Record {
                    service: Some("users".into()),
                    ..record
                },
                service_instance_id: None,
                stream: Stream::Stderr,
                observed: at(5_000),
                raw: None,
            }
        );
    }

    #[test]
    fn a_line_without_a_time_takes_the_read_time() {
        let entry = Entry::from_line(
            "users",
            Stream::Stdout,
            at(5_000),
            br#"{"time":1577836800,"msg":"hi"}"#,
        );
        assert_eq!(entry.record.time, Some(at(5_000)));
        assert_eq!(entry.record.severity, None);
        assert_eq!(entry.record.body, None);
        assert_eq!(entry.record.attrs["msg"], json!("hi"));
        assert_eq!(entry.record.attrs["raw.time"], json!(1577836800));
        assert_eq!(entry.record.service.as_deref(), Some("users"));
        assert_eq!(entry.raw, None);
    }

    #[test]
    fn a_raw_line_is_its_body_without_severity() {
        let entry = Entry::from_line("web", Stream::Stdout, at(7), b"panic: boom");
        assert_eq!(
            entry.record,
            Record {
                time: Some(at(7)),
                body: Some("panic: boom".into()),
                service: Some("web".into()),
                ..Default::default()
            }
        );
        assert_eq!(entry.raw.as_deref(), Some("panic: boom"));
    }

    #[test]
    fn an_in_process_record_is_on_stderr_and_keeps_its_service() {
        let record = Record {
            body: Some("started".into()),
            service: Some("supervisor".into()),
            ..Default::default()
        };
        let entry = Entry::in_process(record, at(9));
        assert_eq!(entry.stream, Stream::Stderr);
        assert_eq!(entry.record.time, Some(at(9)));
        assert_eq!(entry.record.service.as_deref(), Some("supervisor"));
        assert_eq!(entry.raw, None);
    }
}
