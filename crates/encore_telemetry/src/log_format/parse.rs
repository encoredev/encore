//! The parser: a line of process output as a record.

use std::collections::BTreeMap;
use std::time::SystemTime;

use serde_json::Value;

use crate::log_format::keys::{
    self, LEVEL, LOGGER, MESSAGE, SAMPLED, SERVICE, SPAN_ID, TIME, TRACE_ID,
};
use crate::log_format::{Record, Severity, TraceContext};

/// A parsed line.
#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    /// A JSON object: the record it encodes.
    Json(Record),
    /// Anything else: the text as body.
    Raw(Record),
}

impl Parsed {
    pub fn record(&self) -> &Record {
        match self {
            Parsed::Json(r) | Parsed::Raw(r) => r,
        }
    }

    pub fn into_record(self) -> Record {
        match self {
            Parsed::Json(r) | Parsed::Raw(r) => r,
        }
    }
}

/// `line` as a record, a trailing `\n`, then `\r`, stripped. See the
/// [crate docs](crate#parsing).
pub fn parse(line: &[u8]) -> Parsed {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    match object(line) {
        Some(fields) => Parsed::Json(decode(fields)),
        None => Parsed::Raw(Record {
            body: Some(String::from_utf8_lossy(line).into_owned()),
            ..Default::default()
        }),
    }
}

/// `line`'s fields, when it is a JSON object.
fn object(line: &[u8]) -> Option<BTreeMap<String, Value>> {
    if line.trim_ascii_start().first() != Some(&b'{') {
        return None;
    }
    serde_json::from_slice(line).ok()
}

fn decode(fields: BTreeMap<String, Value>) -> Record {
    let mut d = Decoder {
        fields,
        invalid: Vec::new(),
    };
    let time = d.take(TIME, time);
    let severity = d.take(LEVEL, level);
    let body = d.take(MESSAGE, string);
    let scope = d.take(LOGGER, string);
    let trace = d.span();
    let service = d.take(SERVICE, string);

    let Decoder {
        mut fields,
        invalid,
    } = d;
    for (key, value) in invalid {
        let key = keys::raw(key, |k| fields.contains_key(k));
        fields.insert(key, value);
    }
    Record {
        time,
        severity,
        body,
        scope,
        service,
        trace,
        attrs: fields,
    }
}

/// A line's fields while its reserved keys are read.
struct Decoder {
    /// Left unread: the attributes.
    fields: BTreeMap<String, Value>,
    /// Reserved keys whose values were invalid.
    invalid: Vec<(&'static str, Value)>,
}

impl Decoder {
    /// `key`'s value read by `f`, else kept as invalid.
    fn take<T>(&mut self, key: &'static str, f: impl FnOnce(&Value) -> Option<T>) -> Option<T> {
        let value = self.fields.remove(key)?;
        let t = f(&value);
        if t.is_none() {
            self.invalid.push((key, value));
        }
        t
    }

    /// `trace_id` and `span_id`, valid together, and `sampled`, valid as a
    /// boolean with a valid span.
    fn span(&mut self) -> Option<TraceContext> {
        let trace_id = self.fields.remove(TRACE_ID);
        let span_id = self.fields.remove(SPAN_ID);
        let mut span = match (&trace_id, &span_id) {
            (Some(t), Some(s)) => (|| {
                Some(TraceContext {
                    trace_id: id(t.as_str()?)?,
                    span_id: id(s.as_str()?)?,
                    sampled: None,
                })
            })(),
            _ => None,
        };
        if span.is_none() {
            self.invalid.extend(
                [(TRACE_ID, trace_id), (SPAN_ID, span_id)]
                    .into_iter()
                    .filter_map(|(k, v)| v.map(|v| (k, v))),
            );
        }
        let sampled = self.take(SAMPLED, |v| span.and(v.as_bool()));
        if let Some(t) = &mut span {
            t.sampled = sampled;
        }
        span
    }
}

/// An RFC 3339 time.
pub(crate) fn time(v: &Value) -> Option<SystemTime> {
    let t = chrono::DateTime::parse_from_rfc3339(v.as_str()?).ok()?;
    Some(SystemTime::from(t))
}

/// A severity range's name, any case, or an OpenTelemetry severity number.
pub(crate) fn level(v: &Value) -> Option<Severity> {
    match v {
        Value::String(s) => Severity::from_json(s),
        Value::Number(n) => Severity::of(Some(u8::try_from(n.as_u64()?).ok()?), None),
        _ => None,
    }
}

pub(crate) fn string(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}

/// The `N` bytes of a `2N`-digit lowercase hex id, not all zero.
pub(crate) fn id<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 || !s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    (out != [0; N]).then_some(out)
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use proptest::prelude::*;
    use serde_json::json;

    use super::*;
    use crate::log_format::keys::{GCP_LABELS, GCP_SEVERITY, GCP_STACK_TRACE, GCP_TRACE, RESERVED};
    use crate::log_format::{EXCEPTION_MESSAGE, EXCEPTION_STACKTRACE, EXCEPTION_TYPE, Encoder};

    type Object = BTreeMap<String, Value>;

    fn json_value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::from),
            any::<i64>().prop_map(Value::from),
            any::<u64>().prop_map(Value::from),
            any::<f64>().prop_filter_map("finite", |f| serde_json::Number::from_f64(f)
                .map(Value::Number)),
            ".*".prop_map(Value::from),
        ];
        leaf.prop_recursive(3, 16, 4, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                prop::collection::btree_map(".*", inner, 0..4)
                    .prop_map(|m| Value::Object(m.into_iter().collect())),
            ]
        })
    }

    /// Reserved keys, Cloud Logging keys, and semconv attributes.
    const NAMES: &[&str] = &[
        TIME,
        LEVEL,
        MESSAGE,
        LOGGER,
        TRACE_ID,
        SPAN_ID,
        SAMPLED,
        SERVICE,
        GCP_SEVERITY,
        GCP_TRACE,
        GCP_LABELS,
        GCP_STACK_TRACE,
        EXCEPTION_TYPE,
        EXCEPTION_MESSAGE,
        EXCEPTION_STACKTRACE,
        "code.function.name",
        "encore.log",
    ];

    fn attr_name() -> impl Strategy<Value = String> {
        prop_oneof![
            "x\\.[a-z_.]{0,8}",
            prop::sample::select(NAMES).prop_map(str::to_owned),
        ]
    }

    /// Records with any attribute names.
    fn record() -> impl Strategy<Value = Record> {
        let trace = (
            any::<[u8; 16]>(),
            any::<[u8; 8]>(),
            prop::option::of(any::<bool>()),
        )
            .prop_map(|(trace_id, span_id, sampled)| TraceContext {
                trace_id,
                span_id,
                sampled,
            })
            .prop_filter("valid", TraceContext::is_valid);
        (
            0..4_102_444_800_000_000_000u64,
            prop::option::of(prop::sample::select(Severity::ALL.to_vec())),
            prop::option::of(".*"),
            prop::option::of(".*"),
            prop::option::of(".*"),
            prop::option::of(trace),
            prop::collection::btree_map(attr_name(), json_value(), 0..6),
        )
            .prop_map(
                |(nanos, severity, body, scope, service, trace, attrs)| Record {
                    time: Some(UNIX_EPOCH + Duration::from_nanos(nanos)),
                    severity,
                    body,
                    scope,
                    service,
                    trace,
                    attrs,
                },
            )
    }

    fn round_trip(r: &Record) -> Parsed {
        parse(&Encoder::Json.encode(r).unwrap())
    }

    /// Values a reserved key may hold, valid or not.
    fn reserved_value() -> impl Strategy<Value = Value> {
        prop_oneof![
            json_value(),
            (0..30u8).prop_map(Value::from),
            any::<bool>().prop_map(Value::from),
            prop::sample::select(&["info", "WARN", "loud", "WARNING", "notice"][..])
                .prop_map(Value::from),
            prop::sample::select(
                &[
                    "2024-05-01T12:00:00Z",
                    "2024-05-01T12:00:00.123456789+02:00",
                    "noon",
                ][..]
            )
            .prop_map(Value::from),
            "[0-9a-f]{16}|[0-9a-fA-F]{32}|0{16}|0{32}".prop_map(Value::from),
        ]
    }

    fn line() -> impl Strategy<Value = Object> {
        (
            prop::collection::btree_map(
                prop::sample::select(RESERVED).prop_map(str::to_owned),
                reserved_value(),
                0..8,
            ),
            prop::collection::btree_map("(raw\\.)?x\\.[a-z]{0,2}", json_value(), 0..3),
        )
            .prop_map(|(mut fields, attrs)| {
                fields.extend(attrs);
                fields
            })
    }

    proptest! {
        #[test]
        fn records_round_trip(r in record()) {
            prop_assert_eq!(round_trip(&r), Parsed::Json(r.resolve()));
        }

        /// A record whose attributes collide resolves as its line would read.
        #[test]
        fn attributes_resolve_as_a_line_reads(line in line(), r in record()) {
            let attrs = Record { attrs: line.clone(), ..Default::default() };
            prop_assert_eq!(
                parse(&serde_json::to_vec(&line).unwrap()),
                Parsed::Json(attrs.resolve())
            );
            let resolved = r.clone().resolve();
            prop_assert_eq!(resolved.clone().resolve(), resolved);
        }

        /// Each reserved key of a line is read as a field or kept as
        /// `raw.<key>`, every other key as an attribute, and the record reads
        /// back from its encoding.
        #[test]
        fn reserved_values_are_fields_or_raw(line in line()) {
            let mut r = parse(&serde_json::to_vec(&line).unwrap()).into_record();
            let has_time = r.time.is_some();
            r.time = r.time.or(Some(UNIX_EPOCH));
            let encoded: Object = serde_json::from_slice(&Encoder::Json.encode(&r).unwrap()).unwrap();
            for (key, value) in &line {
                if !RESERVED.contains(&key.as_str()) {
                    prop_assert_eq!(r.attrs.get(key), Some(value));
                    continue;
                }
                let raw = r.attrs.get(&format!("raw.{key}")) == Some(value);
                let field = match key.as_str() {
                    TIME => has_time,
                    _ => encoded.get(key) == Some(value)
                        || (key == LEVEL && encoded.contains_key(LEVEL)),
                };
                prop_assert!(raw != field, "{key}: {value} in {r:?}");
            }
            prop_assert_eq!(round_trip(&r).into_record(), r);
        }

        #[test]
        fn other_text_is_raw(
            line in prop::collection::vec(any::<u8>(), 0..64)
                .prop_filter("not an object", |l| l.trim_ascii_start().first() != Some(&b'{'))
        ) {
            let parsed = parse(&line);
            let text = line.strip_suffix(b"\n").unwrap_or(&line);
            let text = text.strip_suffix(b"\r").unwrap_or(text);
            let text = String::from_utf8_lossy(text).into_owned();
            prop_assert_eq!(
                &parsed,
                &Parsed::Raw(Record { body: Some(text.clone()), ..Default::default() })
            );

            let mut r = parsed.into_record();
            r.time = Some(UNIX_EPOCH);
            r.service = Some("svc".into());
            let got: Object = serde_json::from_slice(&Encoder::Json.encode(&r).unwrap()).unwrap();
            let mut want = Object::from([
                (SERVICE.into(), json!("svc")),
                (TIME.into(), json!("1970-01-01T00:00:00Z")),
            ]);
            want.insert(MESSAGE.into(), text.into());
            prop_assert_eq!(got, want);
        }
    }

    #[test]
    fn empty_and_missing_messages_round_trip_distinctly() {
        for line in [
            br#"{"time":"1970-01-01T00:00:00Z","message":""}"#.as_slice(),
            br#"{"time":"1970-01-01T00:00:00Z"}"#,
        ] {
            let record = parse(line).into_record();
            let encoded = Encoder::Json.encode(&record).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&encoded).unwrap(),
                serde_json::from_slice::<Value>(line).unwrap(),
            );
        }
    }

    fn raw(body: &str) -> Parsed {
        Parsed::Raw(Record {
            body: Some(body.into()),
            ..Default::default()
        })
    }

    #[test]
    fn pretty_lines_are_raw() {
        colored::control::set_override(false);
        let r = Record {
            body: Some("hi".into()),
            ..Default::default()
        };
        let line = Encoder::Pretty.encode(&r).unwrap();
        let text = String::from_utf8(line.clone()).unwrap();
        assert_eq!(parse(&line), raw(text.trim_end()));
    }

    #[test]
    fn line_endings_are_stripped() {
        assert_eq!(parse(b"panic: boom\r\n"), raw("panic: boom"));
        assert_eq!(parse(b"a\n\n"), raw("a\n"));
        assert_eq!(parse(b""), raw(""));
        assert_eq!(parse(b"\xffx"), raw("\u{fffd}x"));
    }

    #[test]
    fn non_objects_are_raw() {
        assert_eq!(parse(b"{not json"), raw("{not json"));
        assert_eq!(parse(b"[1,2]"), raw("[1,2]"));
        assert_eq!(parse(b"42"), raw("42"));
    }

    #[test]
    fn a_minimal_line() {
        assert_eq!(
            parse(br#"{"level":"WARN","message":"m"}"#),
            Parsed::Json(Record {
                severity: Some(Severity::Warn),
                body: Some("m".into()),
                ..Default::default()
            })
        );
    }

    #[test]
    fn a_line_without_reserved_keys_is_its_attributes() {
        let line = br#"{"msg":"hi","encore.log":"json","severity":"ERROR"}"#;
        assert_eq!(
            parse(line),
            Parsed::Json(Record {
                attrs: BTreeMap::from([
                    ("msg".into(), json!("hi")),
                    ("encore.log".into(), json!("json")),
                    ("severity".into(), json!("ERROR")),
                ]),
                ..Default::default()
            })
        );
    }

    #[test]
    fn severity_numbers_are_ranges() {
        for (n, want) in [
            (1, Some(Severity::Trace)),
            (17, Some(Severity::Error)),
            (24, Some(Severity::Fatal)),
        ] {
            let line = format!(r#"{{"level":{n}}}"#);
            assert_eq!(parse(line.as_bytes()).into_record().severity, want, "{n}");
        }
        for n in ["0", "25", "9.0", "-1"] {
            let line = format!(r#"{{"level":{n}}}"#);
            let r = parse(line.as_bytes()).into_record();
            assert_eq!(r.severity, None, "{n}");
            assert!(r.attrs.contains_key("raw.level"), "{n}");
        }
    }

    #[test]
    fn invalid_reserved_values_are_raw() {
        let line = br#"{"level":"loud","time":"noon","message":7,"trace_id":"zz","span_id":"0202020202020202","raw.level":"taken","logger":"l"}"#;
        assert_eq!(
            parse(line),
            Parsed::Json(Record {
                scope: Some("l".into()),
                attrs: BTreeMap::from([
                    ("raw.level".into(), json!("taken")),
                    ("raw.raw.level".into(), json!("loud")),
                    ("raw.time".into(), json!("noon")),
                    ("raw.message".into(), json!(7)),
                    ("raw.trace_id".into(), json!("zz")),
                    ("raw.span_id".into(), json!("0202020202020202")),
                ]),
                ..Default::default()
            })
        );
    }

    #[test]
    fn ids_are_lowercase_and_non_zero() {
        for (trace_id, span_id) in [
            ("0101010101010101010101010101010A", "0202020202020202"),
            ("00000000000000000000000000000000", "0202020202020202"),
            ("01010101010101010101010101010101", "0000000000000000"),
        ] {
            let line = format!(r#"{{"trace_id":"{trace_id}","span_id":"{span_id}"}}"#);
            let r = parse(line.as_bytes()).into_record();
            assert_eq!(r.trace, None, "{trace_id} {span_id}");
            assert_eq!(r.attrs["raw.trace_id"], trace_id);
            assert_eq!(r.attrs["raw.span_id"], span_id);
        }
    }

    #[test]
    fn sampled_is_read_with_a_valid_span() {
        let span = r#""trace_id":"01010101010101010101010101010101","span_id":"0202020202020202""#;
        for (sampled, want) in [("true", Some(true)), ("false", Some(false))] {
            let line = format!(r#"{{{span},"sampled":{sampled}}}"#);
            let r = parse(line.as_bytes()).into_record();
            assert_eq!(r.trace.unwrap().sampled, want, "{sampled}");
        }
        let line = format!(r#"{{{span},"sampled":"yes"}}"#);
        let r = parse(line.as_bytes()).into_record();
        assert_eq!(r.trace.unwrap().sampled, None);
        assert_eq!(r.attrs["raw.sampled"], "yes");
        let r = parse(br#"{"sampled":true}"#).into_record();
        assert_eq!(r.trace, None);
        assert_eq!(r.attrs["raw.sampled"], true);
    }

    #[test]
    fn time_with_an_offset_and_nanoseconds() {
        let line = br#"{"time":"1970-01-01T02:00:01.000000001+02:00"}"#;
        assert_eq!(
            parse(line).into_record().time,
            Some(UNIX_EPOCH + Duration::from_nanos(1_000_000_001))
        );
    }

    #[test]
    fn gcp_lines_read_as_attributes() {
        let r = Record {
            severity: Some(Severity::Error),
            service: Some("billing".into()),
            ..Default::default()
        };
        let line = Encoder::Gcp { project: None }.encode(&r).unwrap();
        let r = parse(&line).into_record();
        assert_eq!(r.severity, None);
        assert_eq!(r.attrs[GCP_SEVERITY], "ERROR");
        assert_eq!(r.attrs[GCP_LABELS], json!({SERVICE: "billing"}));
    }
}
