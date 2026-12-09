//! Console encoders and their parser: a log record as one line of process
//! output, and back.
//!
//! The JSON lines follow the [Encore log format](mod@format), a public format
//! any program may print.
//!
//! # Encoders
//!
//! [`Encoder::encode`] prints a [`Record`] newline-terminated:
//!
//! - `json`: one line in the Encore log format: the record
//!   [resolved](Record::resolve), its fields under the reserved keys, the
//!   current time when it has none. The fields come first, in the format's
//!   order, then attributes sorted by name.
//! - `gcp`: one line with Cloud Logging's keys, for the log collector on
//!   GCP, of the record resolved: its fields first, then attributes sorted
//!   by name. Never parsed: programs print `json`. An
//!   attribute named like a key written for the record is `raw.<key>`; the
//!   service joins a `logging.googleapis.com/labels` attribute.
//! - `pretty`: a human-readable line for a terminal, the level column blank
//!   when severity is unset, then any stack trace indented on lines of its
//!   own.
//!
//! # Parsing
//!
//! [`parse`] reads one line (a trailing `\n`, then `\r`, stripped):
//!
//! - a JSON object is the record it encodes ([`Parsed::Json`]): each reserved
//!   key with a valid value is its field, one with an invalid value is kept
//!   as `raw.<key>`, every other key is an attribute. A field the line lacks
//!   stays unset.
//! - anything else, `pretty` lines included, is a raw record: the text, lossy
//!   UTF-8, as body, severity unset ([`Parsed::Raw`]).

use std::collections::BTreeMap;
use std::time::SystemTime;

use serde_json::Value;

mod encoder;
mod keys;
mod parse;
mod pretty;

pub use encoder::{Encoder, raw_attrs_fit};
pub use parse::{Parsed, parse};

#[doc = include_str!("FORMAT.md")]
pub mod format {}

/// Attribute names of the Encore log format, from the semantic convention
/// registry (`crates/encore_telemetry/semconv/model/cloud/logs.yaml`).
pub use crate::semconv::attr::{
    CODE_COLUMN_NUMBER, CODE_FILE_PATH, CODE_FUNCTION_NAME, CODE_LINE_NUMBER, EXCEPTION_MESSAGE,
    EXCEPTION_STACKTRACE, EXCEPTION_TYPE,
};

/// One log record, as the console encoders print it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Record {
    /// When the record was made. JSON encoders print the current time when
    /// unset.
    pub time: Option<SystemTime>,
    /// Encoders print no level when `None`.
    pub severity: Option<Severity>,
    /// `None` means the message is absent; an empty string is a message.
    pub body: Option<String>,
    /// The instrumentation scope (logger name); for Rust, the `log` or
    /// `tracing` target.
    pub scope: Option<String>,
    /// The process the record comes from, as OTel's `service.name`.
    pub service: Option<String>,
    /// The span the record belongs to.
    pub trace: Option<TraceContext>,
    /// Values keep their JSON types. Names follow OpenTelemetry semantic
    /// conventions where one applies: `exception.*` for an exception,
    /// `code.*` for the caller.
    pub attrs: BTreeMap<String, Value>,
}

/// A record's span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    /// The sampled trace flag; `None` when unknown.
    pub sampled: Option<bool>,
}

impl Record {
    /// The record as a line would hold it: an attribute named like a
    /// reserved key of the Encore log format with a valid value is that
    /// field, overriding the record's; one with an invalid value is
    /// `raw.<key>`. `trace_id` and `span_id` replace their half of a valid
    /// span, or make one together; `sampled` needs a span.
    pub fn resolve(mut self) -> Record {
        use keys::{LEVEL, LOGGER, MESSAGE, SAMPLED, SERVICE, SPAN_ID, TIME, TRACE_ID};
        if !keys::RESERVED.iter().any(|k| self.attrs.contains_key(*k)) {
            return self;
        }
        /// `key`'s attribute, read by `f` into the record, else invalid.
        fn read(
            attrs: &mut BTreeMap<String, Value>,
            invalid: &mut Vec<(&'static str, Value)>,
            key: &'static str,
            f: impl FnOnce(&Value) -> bool,
        ) {
            if let Some(v) = attrs.remove(key)
                && !f(&v)
            {
                invalid.push((key, v));
            }
        }
        let mut attrs = std::mem::take(&mut self.attrs);
        let mut invalid = Vec::new();
        read(&mut attrs, &mut invalid, TIME, |v| {
            parse::time(v).map(|t| self.time = Some(t)).is_some()
        });
        read(&mut attrs, &mut invalid, LEVEL, |v| {
            parse::level(v).map(|s| self.severity = Some(s)).is_some()
        });
        read(&mut attrs, &mut invalid, MESSAGE, |v| {
            parse::string(v).map(|s| self.body = Some(s)).is_some()
        });
        read(&mut attrs, &mut invalid, LOGGER, |v| {
            parse::string(v).map(|s| self.scope = Some(s)).is_some()
        });
        read(&mut attrs, &mut invalid, SERVICE, |v| {
            parse::string(v).map(|s| self.service = Some(s)).is_some()
        });

        let trace_id = attrs.remove(TRACE_ID);
        let span_id = attrs.remove(SPAN_ID);
        let new_trace = trace_id.as_ref().and_then(|v| parse::id(v.as_str()?));
        let new_span = span_id.as_ref().and_then(|v| parse::id(v.as_str()?));
        let span = match self.trace.filter(TraceContext::is_valid) {
            Some(t) => Some(TraceContext {
                trace_id: new_trace.unwrap_or(t.trace_id),
                span_id: new_span.unwrap_or(t.span_id),
                sampled: t.sampled,
            }),
            None => new_trace
                .zip(new_span)
                .map(|(trace_id, span_id)| TraceContext {
                    trace_id,
                    span_id,
                    sampled: None,
                }),
        };
        for (key, value, valid) in [
            (TRACE_ID, trace_id, new_trace.is_some()),
            (SPAN_ID, span_id, new_span.is_some()),
        ] {
            if let Some(v) = value.filter(|_| span.is_none() || !valid) {
                invalid.push((key, v));
            }
        }
        if span.is_some() {
            self.trace = span;
        }
        read(&mut attrs, &mut invalid, SAMPLED, |v| {
            match (&mut self.trace, v) {
                (Some(t), Value::Bool(b)) if span.is_some() => {
                    t.sampled = Some(*b);
                    true
                }
                _ => false,
            }
        });

        for (key, value) in invalid {
            let key = keys::raw(key, |k| attrs.contains_key(k));
            attrs.insert(key, value);
        }
        self.attrs = attrs;
        self
    }
}

impl TraceContext {
    /// Whether both ids are non-zero; encoders write only a valid span.
    pub fn is_valid(&self) -> bool {
        self.trace_id != [0; 16] && self.span_id != [0; 8]
    }
}

/// A record's severity: one of OTel's six severity ranges, the granularity
/// the encoders print.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl Severity {
    pub const ALL: [Severity; 6] = [
        Severity::Trace,
        Severity::Debug,
        Severity::Info,
        Severity::Warn,
        Severity::Error,
        Severity::Fatal,
    ];

    /// The range of OTel severity `number` (1–24), else of `text` by prefix
    /// (`trace`, `debug`, `info`, `warn`, `error`, `fatal` or `crit`, any
    /// case).
    pub fn of(number: Option<u8>, text: Option<&str>) -> Option<Self> {
        if let Some(n @ 1..=24) = number {
            return Some(Self::ALL[(n as usize - 1) / 4]);
        }
        let text = text?.to_ascii_lowercase();
        [
            ("trace", Severity::Trace),
            ("debug", Severity::Debug),
            ("info", Severity::Info),
            ("warn", Severity::Warn),
            ("error", Severity::Error),
            ("fatal", Severity::Fatal),
            ("crit", Severity::Fatal),
        ]
        .into_iter()
        .find_map(|(prefix, s)| text.starts_with(prefix).then_some(s))
    }

    /// The level of a line's text: a range's name, any case.
    fn from_json(text: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|s| s.json().eq_ignore_ascii_case(text))
    }

    /// The OTel severity number of the range's first level.
    pub fn number(self) -> u8 {
        self as u8 * 4 + 1
    }

    /// OTel's short name of the range (`TRACE`, …).
    pub fn name(self) -> &'static str {
        match self {
            Severity::Trace => "TRACE",
            Severity::Debug => "DEBUG",
            Severity::Info => "INFO",
            Severity::Warn => "WARN",
            Severity::Error => "ERROR",
            Severity::Fatal => "FATAL",
        }
    }

    /// The `json` encoder's name.
    fn json(self) -> &'static str {
        match self {
            Severity::Trace => "trace",
            Severity::Debug => "debug",
            Severity::Info => "info",
            Severity::Warn => "warn",
            Severity::Error => "error",
            Severity::Fatal => "fatal",
        }
    }

    /// Cloud Logging's `LogSeverity`.
    fn gcp(self) -> &'static str {
        match self {
            Severity::Trace | Severity::Debug => "DEBUG",
            Severity::Info => "INFO",
            Severity::Warn => "WARNING",
            Severity::Error => "ERROR",
            Severity::Fatal => "CRITICAL",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severity_from_number_then_text() {
        assert_eq!(Severity::of(Some(24), Some("info")), Some(Severity::Fatal));
        assert_eq!(Severity::of(Some(1), None), Some(Severity::Trace));
        assert_eq!(Severity::of(Some(14), None), Some(Severity::Warn));
        assert_eq!(Severity::of(Some(0), Some("WARNING")), Some(Severity::Warn));
        assert_eq!(Severity::of(None, Some("critical")), Some(Severity::Fatal));
        assert_eq!(Severity::of(None, Some("notice")), None);
        assert_eq!(Severity::of(None, None), None);
    }

    #[test]
    fn level_names() {
        assert_eq!(Severity::from_json("WARN"), Some(Severity::Warn));
        assert_eq!(Severity::from_json("warning"), None);
        for s in Severity::ALL {
            assert_eq!(Severity::from_json(s.json()), Some(s));
        }
    }

    #[test]
    fn severity_numbers() {
        let numbers: Vec<u8> = Severity::ALL.iter().map(|s| s.number()).collect();
        assert_eq!(numbers, [1, 5, 9, 13, 17, 21]);
        for s in Severity::ALL {
            assert_eq!(Severity::of(Some(s.number()), None), Some(s));
            assert_eq!(Severity::of(None, Some(s.name())), Some(s));
        }
    }
}
