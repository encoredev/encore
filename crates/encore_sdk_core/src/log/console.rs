//! The console: host log records and the runtime's own lines printed on
//! stderr in the Encore log format, by one writer, for the hosts that print
//! through the core rather than their own writer (the Go SDK).
//!
//! The writer is `encore_telemetry::console`'s, as Rust programs print with:
//! `ENCORE_LOG_FORMAT` and `ENCORE_NOLOG` override the format. Lines are
//! written on the calling thread, in order with the process's other output:
//! a host has no way to wait for a queue to drain on its way out.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::LazyLock;

use encore_telemetry::console::{ConsoleWriter, Delivery, Encoder};

use super::encode::{own_record, record};
use super::{HostRecord, Line, set_handler};
use crate::telemetry::context::CONTEXT_BYTES_LEN;

static ENCODER: LazyLock<Encoder> =
    LazyLock::new(|| Encoder::Json.with_env(|k| std::env::var(k).ok()));
static WRITER: LazyLock<ConsoleWriter> =
    LazyLock::new(|| ConsoleWriter::new(ENCODER.clone()).with_delivery(Delivery::Direct));

/// Whether the host console prints records. The format is fixed on first use.
pub fn enabled() -> bool {
    *ENCODER != Encoder::Off
}

/// Prints `r`. Never panics: a record that cannot be printed is dropped.
///
/// The host's attributes are JSON, which the Encore log format holds as it
/// is: written into the line without being parsed first, unless one is
/// named like a field of the line or of the record, which then takes
/// `raw.<name>`, or the format is another.
pub fn emit(r: &HostRecord) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if !enabled() {
            return;
        }
        if *ENCODER == Encoder::Json
            && let Some(raw) = raw_attrs(r.attrs_json)
            && WRITER.emit_with_raw(own_record(r), &raw)
        {
            return;
        }
        WRITER.emit(record(r))
    }));
}

/// The attributes of `attrs_json`, a JSON object, by name, each value as its
/// JSON text: `None` if it is not one, or a name needs unescaping. A name
/// given twice is its last value's, as when parsed.
fn raw_attrs(attrs_json: &[u8]) -> Option<Vec<(&str, &serde_json::value::RawValue)>> {
    if attrs_json.is_empty() {
        return Some(Vec::new());
    }
    let attrs: std::collections::BTreeMap<&str, &serde_json::value::RawValue> =
        serde_json::from_slice(attrs_json).ok()?;
    Some(attrs.into_iter().collect())
}

/// Prints the runtime's own lines from now on, under the runtime's logger,
/// with the lines logged before.
pub fn print_runtime_lines() {
    set_handler(Some(Box::new(|line: &Line| emit_line(line))));
}

fn emit_line(line: &Line) {
    if !enabled() {
        return;
    }
    let attrs = serde_json::to_vec(&line.fields).unwrap_or_default();
    let ctx = line.trace.map(|t| {
        let mut b = [0u8; CONTEXT_BYTES_LEN];
        b[..16].copy_from_slice(&t.trace_id.to_bytes());
        b[16..24].copy_from_slice(&t.span_id.to_bytes());
        b[24] = t.trace_flags.map_or(0, |f| f.to_u8());
        b
    });
    emit(&HostRecord {
        level: severity(line.level),
        message: Some(line.message.as_bytes()),
        span_ctx: ctx.as_ref().map(|b| &b[..]),
        runtime_target: line.target.as_bytes(),
        attrs_json: &attrs,
        ..Default::default()
    });
}

/// The OpenTelemetry severity number of a `log` level.
fn severity(level: log::Level) -> u8 {
    match level {
        log::Level::Error => 17,
        log::Level::Warn => 13,
        log::Level::Info => 9,
        log::Level::Debug => 5,
        log::Level::Trace => 1,
    }
}

#[cfg(test)]
mod tests {
    use encore_telemetry::console::Encoder;

    use super::*;

    /// The line of `r` with its attributes as they are, if they fit; and
    /// with them parsed.
    fn both(r: &HostRecord) -> (Option<Vec<u8>>, Vec<u8>) {
        let raw = raw_attrs(r.attrs_json);
        let fast = raw.and_then(|raw| {
            let own = own_record(r);
            encore_telemetry::log_format::raw_attrs_fit(&own, &raw)
                .then(|| Encoder::Json.encode_with_raw(own, &raw))
                .flatten()
        });
        (fast, Encoder::Json.encode_owned(record(r)).unwrap())
    }

    fn host(attrs_json: &'static [u8]) -> HostRecord<'static> {
        HostRecord {
            level: 9,
            time_unix_nanos: 1_700_000_000_000_000_000,
            message: Some(b"adding user"),
            logger: b"users",
            span_ctx: Some(&[7; CONTEXT_BYTES_LEN]),
            code_line: 42,
            code_file: b"users.go",
            attrs_json,
            ..Default::default()
        }
    }

    /// Attributes written as they are make the line they would parsed: the
    /// same bytes for compact JSON, in the same order.
    #[test]
    fn raw_attributes_make_the_line_parsed_ones_do() {
        for attrs in [
            &b""[..],
            br#"{}"#,
            br#"{"user":"grace","id":42,"ok":true,"err":"boom"}"#,
            br#"{"z":1,"a":{"nested":[1,"two",null]},"m":-0.5}"#,
            br#"{"dup":1,"dup":2}"#,
            br#"{"emoji":"\u00e9 ok","html":"<b>"}"#,
        ] {
            let r = host(attrs);
            let (fast, parsed) = both(&r);
            let fast = fast.unwrap_or_else(|| {
                panic!("{} took the parsed path", String::from_utf8_lossy(attrs))
            });
            let as_json = |b: &[u8]| serde_json::from_slice::<serde_json::Value>(b).unwrap();
            assert_eq!(
                as_json(&fast),
                as_json(&parsed),
                "{}",
                String::from_utf8_lossy(attrs)
            );
            if !attrs.contains(&b'\\') && !attrs.windows(5).any(|w| w == b"\"dup\"") {
                assert_eq!(
                    String::from_utf8_lossy(&fast),
                    String::from_utf8_lossy(&parsed),
                    "{}",
                    String::from_utf8_lossy(attrs)
                );
            }
        }
    }

    /// Attributes named like a field of the line or of the record, or not an
    /// object at all, take the parsed path, which renames them.
    #[test]
    fn attributes_that_need_renaming_are_parsed() {
        for attrs in [
            &br#"{"message":"theirs"}"#[..],
            br#"{"level":"warn"}"#,
            br#"{"code.line.number":7}"#,
            br#"{"na\"me":1}"#,
            br#"[1,2]"#,
            br#"not json"#,
        ] {
            let (fast, _) = both(&host(attrs));
            assert!(fast.is_none(), "{}", String::from_utf8_lossy(attrs));
        }
    }

    /// Attributes spread over lines, as JSON may be, are parsed and encoded
    /// again: written as they are, they would break the record's line.
    #[test]
    fn attributes_over_several_lines_are_parsed() {
        for attrs in [
            &b"{\"user\":{\n  \"id\": 42\n}}"[..],
            b"{\"ids\":[1,\r\n2]}",
        ] {
            let (fast, parsed) = both(&host(attrs));
            assert!(fast.is_none(), "{}", String::from_utf8_lossy(attrs));
            assert_eq!(parsed.iter().filter(|&&b| b == b'\n').count(), 1);
            assert_eq!(parsed.last(), Some(&b'\n'));
        }
        // A line break in a string is escaped, and no break of the line.
        let (fast, _) = both(&host(br#"{"note":"one\ntwo"}"#));
        assert!(fast.is_some());
    }
}
