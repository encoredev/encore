//! A host's log record as one line in the Encore log format, for the
//! logging integrations of the host languages, which print it.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use encore_telemetry::log_format::{
    CODE_COLUMN_NUMBER, CODE_FILE_PATH, CODE_FUNCTION_NAME, CODE_LINE_NUMBER, EXCEPTION_MESSAGE,
    EXCEPTION_STACKTRACE, EXCEPTION_TYPE, Encoder, Record, Severity, TraceContext,
};
use encore_telemetry::semconv::attr::ENCORE_RUNTIME_TARGET;
use serde_json::Value;

use crate::telemetry::context::CONTEXT_BYTES_LEN;

/// The attribute holding `attrs_json` when it is not a JSON object.
pub const RAW_ATTRIBUTES: &str = "raw.attributes";

/// The logger of the runtime's own lines.
pub const RUNTIME_LOGGER: &str = encore_telemetry::scope::SDK;

/// One log record, as a host's logging integration gives it. Strings are
/// UTF-8, invalid sequences replaced; an empty one is none.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostRecord<'a> {
    /// The OpenTelemetry severity number, 1–24; other values: none.
    pub level: u8,
    /// When the record was made; 0: now.
    pub time_unix_nanos: u64,
    /// The message, including an explicitly empty one.
    pub message: Option<&'a [u8]>,
    /// The logger name.
    pub logger: &'a [u8],
    /// The span's 25-byte context (trace id, span id, flags), the sampled
    /// flag its low bit; any other length: none.
    pub span_ctx: Option<&'a [u8]>,
    /// The exception's type, message, and stack trace in the language's
    /// native format.
    pub exception_type: &'a [u8],
    pub exception_message: &'a [u8],
    pub exception_stacktrace: &'a [u8],
    /// The caller: its function's fully qualified name, source file, line,
    /// and column; 0: none.
    pub code_function: &'a [u8],
    pub code_file: &'a [u8],
    pub code_line: u32,
    pub code_column: u32,
    /// The runtime module a line of the runtime's own comes from. Such a
    /// line logs under [`RUNTIME_LOGGER`], in place of `logger`.
    pub runtime_target: &'a [u8],
    /// A JSON object of the user's attributes, values keeping their JSON
    /// types; empty: none. Anything else is the string attribute
    /// [`RAW_ATTRIBUTES`].
    pub attrs_json: &'a [u8],
}

/// `r` as one newline-terminated line in the Encore log format: the record
/// [resolved](Record::resolve), so attributes named like reserved keys are
/// their fields when valid and `raw.<key>` otherwise. An attribute named
/// like one of `r`'s own fields is `raw.<key>`. Never panics: should
/// encoding fail, the line holds only the message.
pub fn encode(r: &HostRecord) -> Vec<u8> {
    catch_unwind(AssertUnwindSafe(|| Encoder::Json.encode_owned(record(r))))
        .ok()
        .flatten()
        .or_else(|| {
            catch_unwind(AssertUnwindSafe(|| {
                let fallback = Record {
                    body: message(r),
                    ..Default::default()
                };
                Encoder::Json.encode_owned(fallback)
            }))
            .ok()
            .flatten()
        })
        .unwrap_or_else(|| b"{}\n".to_vec())
}

fn message(r: &HostRecord) -> Option<String> {
    r.message.map(|b| String::from_utf8_lossy(b).into_owned())
}

pub(super) fn record(r: &HostRecord) -> Record {
    let attrs = if r.attrs_json.is_empty() {
        BTreeMap::new()
    } else {
        serde_json::from_slice(r.attrs_json)
            .unwrap_or_else(|_| BTreeMap::from([(RAW_ATTRIBUTES.to_owned(), string(r.attrs_json))]))
    };
    record_with(r, attrs)
}

/// `r` without the attributes of its `attrs_json`: for a writer given them
/// as they are (see [`super::console`]).
pub(super) fn own_record(r: &HostRecord) -> Record {
    record_with(r, BTreeMap::new())
}

/// `r`, with `attrs` as its host's attributes.
fn record_with(r: &HostRecord, mut attrs: BTreeMap<String, Value>) -> Record {
    let time = match r.time_unix_nanos {
        0 => SystemTime::now(),
        n => UNIX_EPOCH + Duration::from_nanos(n),
    };
    let trace = r
        .span_ctx
        .filter(|c| c.len() == CONTEXT_BYTES_LEN)
        .map(|c| TraceContext {
            trace_id: c[..16].try_into().expect("16 bytes"),
            span_id: c[16..24].try_into().expect("8 bytes"),
            sampled: Some(c[24] & 1 == 1),
        });
    let strings = [
        (EXCEPTION_TYPE, r.exception_type),
        (EXCEPTION_MESSAGE, r.exception_message),
        (EXCEPTION_STACKTRACE, r.exception_stacktrace),
        (CODE_FUNCTION_NAME, r.code_function),
        (CODE_FILE_PATH, r.code_file),
        (ENCORE_RUNTIME_TARGET, r.runtime_target),
    ];
    let numbers = [
        (CODE_LINE_NUMBER, r.code_line),
        (CODE_COLUMN_NUMBER, r.code_column),
    ];
    let own = strings
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| (k, string(v)))
        .chain(
            numbers
                .into_iter()
                .filter(|(_, v)| *v != 0)
                .map(|(k, v)| (k, Value::from(v))),
        );
    for (key, value) in own {
        if let Some(theirs) = attrs.insert(key.to_owned(), value) {
            let mut raw = format!("raw.{key}");
            while attrs.contains_key(&raw) {
                raw.insert_str(0, "raw.");
            }
            attrs.insert(raw, theirs);
        }
    }
    let logger = if r.runtime_target.is_empty() {
        r.logger
    } else {
        RUNTIME_LOGGER.as_bytes()
    };
    Record {
        time: Some(time),
        severity: Severity::of(Some(r.level), None),
        body: message(r),
        scope: (!logger.is_empty()).then(|| String::from_utf8_lossy(logger).into_owned()),
        service: None,
        trace,
        attrs,
    }
}

fn string(b: &[u8]) -> Value {
    Value::String(String::from_utf8_lossy(b).into_owned())
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, json};

    use super::*;

    const SPAN: [u8; 25] = [
        0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e, 0x47,
        0x36, 0x00, 0xf0, 0x67, 0xaa, 0x0b, 0xa9, 0x02, 0xb7, 0x01,
    ];

    fn line(r: &HostRecord) -> String {
        String::from_utf8(encode(r)).unwrap()
    }

    fn object(r: &HostRecord) -> Map<String, Value> {
        serde_json::from_slice(&encode(r)).unwrap()
    }

    #[test]
    fn a_record_with_attributes_span_exception_and_a_collision() {
        let r = HostRecord {
            level: 17,
            time_unix_nanos: 1_700_000_000_123_456_789,
            message: Some(b"charge failed"),
            logger: b"billing",
            span_ctx: Some(&SPAN),
            exception_type: b"CardError",
            exception_message: b"declined",
            attrs_json: br#"{"n":1.5,"message":7,"raw.message":"taken"}"#,
            ..Default::default()
        };
        assert_eq!(
            line(&r),
            concat!(
                r#"{"time":"2023-11-14T22:13:20.123456789Z","level":"error","#,
                r#""message":"charge failed","logger":"billing","#,
                r#""trace_id":"4bf92f3577b34da6a3ce929d0e0e4736","span_id":"00f067aa0ba902b7","#,
                r#""sampled":true,"exception.message":"declined","exception.type":"CardError","#,
                r#""n":1.5,"raw.message":"taken","raw.raw.message":7}"#,
                "\n"
            )
        );
    }

    #[test]
    fn exception_and_caller_under_their_conventions() {
        let got = object(&HostRecord {
            exception_type: b"ValueError",
            exception_message: b"bad",
            exception_stacktrace: b"Traceback",
            code_function: b"main.run",
            code_file: b"/app/main.py",
            code_line: 12,
            code_column: 3,
            ..Default::default()
        });
        assert_eq!(got["exception.type"], "ValueError");
        assert_eq!(got["exception.message"], "bad");
        assert_eq!(got["exception.stacktrace"], "Traceback");
        assert_eq!(got["code.function.name"], "main.run");
        assert_eq!(got["code.file.path"], "/app/main.py");
        assert_eq!(got["code.line.number"], 12);
        assert_eq!(got["code.column.number"], 3);
    }

    #[test]
    fn a_user_attribute_named_like_a_field_is_raw() {
        let got = object(&HostRecord {
            exception_type: b"E",
            code_line: 4,
            attrs_json: br#"{"exception.type":"mine","raw.exception.type":1,"code.line.number":"x","code.file.path":"kept"}"#,
            ..Default::default()
        });
        assert_eq!(got["exception.type"], "E");
        assert_eq!(got["raw.exception.type"], 1);
        assert_eq!(got["raw.raw.exception.type"], "mine");
        assert_eq!(got["code.line.number"], 4);
        assert_eq!(got["raw.code.line.number"], "x");
        assert_eq!(got["code.file.path"], "kept");
    }

    #[test]
    fn a_runtime_line_logs_under_the_runtime_logger() {
        let got = object(&HostRecord {
            logger: b"app",
            runtime_target: b"encore_sdk_core::pubsub",
            ..Default::default()
        });
        assert_eq!(got["logger"], RUNTIME_LOGGER);
        assert_eq!(got["encore.runtime.target"], "encore_sdk_core::pubsub");
        let got = object(&HostRecord {
            logger: b"app",
            ..Default::default()
        });
        assert_eq!(got["logger"], "app");
        assert!(!got.contains_key("encore.runtime.target"));
    }

    #[test]
    fn severity_numbers_print_their_range() {
        for (level, want) in [
            (1, json!("trace")),
            (6, json!("debug")),
            (14, json!("warn")),
        ] {
            let got = object(&HostRecord {
                level,
                ..Default::default()
            });
            assert_eq!(got["level"], want, "{level}");
        }
        for level in [0, 25] {
            let got = object(&HostRecord {
                level,
                ..Default::default()
            });
            assert!(!got.contains_key("level"), "{level}");
        }
    }

    #[test]
    fn unset_fields_are_left_out_and_time_is_now() {
        let before = SystemTime::now();
        let got = object(&HostRecord::default());
        assert_eq!(got.keys().collect::<Vec<_>>(), ["time"]);
        let time = chrono::DateTime::parse_from_rfc3339(got["time"].as_str().unwrap()).unwrap();
        assert!(SystemTime::from(time) >= before);
    }

    #[test]
    fn an_unsampled_or_invalid_span() {
        let mut ctx = SPAN;
        ctx[24] = 0;
        let got = object(&HostRecord {
            span_ctx: Some(&ctx),
            ..Default::default()
        });
        assert_eq!(got["sampled"], false);
        for ctx in [&[0u8; 25][..], &SPAN[..24]] {
            let got = object(&HostRecord {
                span_ctx: Some(ctx),
                ..Default::default()
            });
            assert!(!got.contains_key("trace_id"));
        }
    }

    #[test]
    fn invalid_input() {
        let got = object(&HostRecord {
            message: Some(b"bad \xff"),
            logger: b"",
            attrs_json: b"[1,",
            ..Default::default()
        });
        assert_eq!(got["message"], "bad \u{fffd}");
        assert_eq!(got[RAW_ATTRIBUTES], "[1,");
        assert!(!got.contains_key("logger"));
        let got = object(&HostRecord {
            attrs_json: b"[1]",
            ..Default::default()
        });
        assert_eq!(got[RAW_ATTRIBUTES], "[1]");
    }
}
