//! The encoders: a record as one line in the deploy target's format.

use std::borrow::Cow;
use std::time::SystemTime;

#[cfg(feature = "runtime-config")]
use encore_runtimecfg::pb::environment::Cloud;
use serde_json::Value;

use crate::log_format::keys::{
    self, GCP_LABELS, GCP_SEVERITY, GCP_SPAN_ID, GCP_STACK_TRACE, GCP_TRACE, GCP_TRACE_SAMPLED,
    LEVEL, LOGGER, MESSAGE, RESERVED, SAMPLED, SERVICE, SPAN_ID, TIME, TRACE_ID,
};
use crate::log_format::{EXCEPTION_STACKTRACE, Record, TraceContext, pretty};

/// How a record prints: one line in the deploy target's format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Encoder {
    /// A JSON object with platform-neutral keys.
    Json,
    /// A JSON object with Cloud Logging keys. With `project`, span ids are
    /// Cloud Trace references.
    Gcp { project: Option<String> },
    /// A human-readable line.
    Pretty,
    /// Nothing.
    Off,
}

impl Encoder {
    /// The log collector's console encoder for the cloud it runs in (runtime
    /// config's `Environment.cloud`): Cloud Logging's keys on GCP, JSON
    /// elsewhere. Programs print JSON, which the collector converts.
    #[cfg(feature = "runtime-config")]
    pub fn for_cloud(cloud: Cloud) -> Self {
        match cloud {
            Cloud::Gcp => Encoder::Gcp { project: None },
            Cloud::Local | Cloud::Unspecified | Cloud::Encore | Cloud::Aws | Cloud::Azure => {
                Encoder::Json
            }
        }
    }

    /// `self` overridden by `ENCORE_LOG_FORMAT` (`json`, `gcp`, `pretty`,
    /// `off`; other values ignored) and a non-empty `ENCORE_NOLOG` (off). The
    /// `gcp` encoder takes its project from `GOOGLE_CLOUD_PROJECT`, else
    /// `GCLOUD_PROJECT`; without one, Cloud Logging cannot link lines to
    /// their trace and gets plain `trace_id`/`span_id`.
    pub fn with_env(self, var: impl Fn(&str) -> Option<String>) -> Self {
        if var("ENCORE_NOLOG").is_some_and(|v| !v.is_empty()) {
            return Encoder::Off;
        }
        let encoder = match var("ENCORE_LOG_FORMAT").as_deref() {
            Some("json") => Encoder::Json,
            Some("gcp") => Encoder::Gcp { project: None },
            Some("pretty") => Encoder::Pretty,
            Some("off") => Encoder::Off,
            _ => self,
        };
        match encoder {
            Encoder::Gcp { .. } => Encoder::Gcp {
                project: var("GOOGLE_CLOUD_PROJECT")
                    .or_else(|| var("GCLOUD_PROJECT"))
                    .filter(|p| !p.is_empty()),
            },
            other => other,
        }
    }

    /// `record`'s line, newline-terminated; `None` when off. See the
    /// [crate docs](crate#encoders).
    pub fn encode(&self, record: &Record) -> Option<Vec<u8>> {
        match self {
            Encoder::Off => None,
            _ => self.encode_owned(record.clone()),
        }
    }

    /// [`Self::encode`], taking the record.
    pub fn encode_owned(&self, record: Record) -> Option<Vec<u8>> {
        let mut buf = match self {
            Encoder::Json => json(&record.resolve()),
            Encoder::Gcp { project } => gcp(record.resolve(), project.as_deref()),
            Encoder::Pretty => pretty::encode(&record.resolve()).into_bytes(),
            Encoder::Off => return None,
        };
        buf.push(b'\n');
        Some(buf)
    }
}

/// A value to write.
enum V<'a> {
    Str(&'a str),
    Bool(bool),
    Json(&'a Value),
    Owned(Value),
    /// JSON text, written as it is.
    Raw(&'a serde_json::value::RawValue),
}

/// Keys and values in the order they print: the record's fields, then
/// attributes sorted by name.
type Entries<'a> = Vec<(Cow<'a, str>, V<'a>)>;

/// `entries` as a JSON object; the attributes, from `fields` on, sorted
/// first when `sort`.
fn write(mut entries: Entries, fields: usize, sort: bool) -> Vec<u8> {
    if sort {
        entries[fields..].sort_unstable_by(|a, b| a.0.cmp(&b.0));
    }
    let mut out = Vec::with_capacity(256);
    out.push(b'{');
    for (i, (key, value)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        let _ = serde_json::to_writer(&mut out, key.as_ref());
        out.push(b':');
        let _ = match value {
            V::Str(s) => serde_json::to_writer(&mut out, s),
            V::Bool(b) => serde_json::to_writer(&mut out, b),
            V::Json(v) => serde_json::to_writer(&mut out, v),
            V::Owned(v) => serde_json::to_writer(&mut out, v),
            V::Raw(v) => {
                out.extend_from_slice(v.get().as_bytes());
                Ok(())
            }
        };
    }
    out.push(b'}');
    out
}

impl Encoder {
    /// `record` as [`Self::encode_owned`] encodes it, but for `raw`
    /// attributes besides its own: JSON text, written as it is rather than
    /// parsed first, for the Encore log format only (`None` with another
    /// encoder). `raw` must be sorted by name, without duplicates, and name
    /// no reserved key nor an attribute of the record's, which would need
    /// the record resolved with them: see [`raw_attrs_fit`].
    pub fn encode_with_raw(
        &self,
        record: Record,
        raw: &[(&str, &serde_json::value::RawValue)],
    ) -> Option<Vec<u8>> {
        if !matches!(self, Encoder::Json) {
            return None;
        }
        let record = record.resolve();
        let mut buf = json_with(&record, raw);
        buf.push(b'\n');
        Some(buf)
    }
}

/// Whether `raw` attributes may be written beside `record`'s with
/// [`Encoder::encode_with_raw`]: none is a reserved key or an attribute the
/// record has, and none's text holds a line break, which JSON allows between
/// its tokens and which would end the line the record is. `raw` must be
/// sorted by name, without duplicates.
pub fn raw_attrs_fit(record: &Record, raw: &[(&str, &serde_json::value::RawValue)]) -> bool {
    raw.iter().all(|(k, v)| {
        !RESERVED.contains(k)
            && !record.attrs.contains_key(*k)
            && !v.get().bytes().any(|b| matches!(b, b'\n' | b'\r'))
    })
}

/// `r`, resolved, in the Encore log format: a JSON object, the reserved keys
/// first in [`RESERVED`]'s order, then attributes sorted by name.
fn json(r: &Record) -> Vec<u8> {
    json_with(r, &[])
}

/// [`json`], with `raw` attributes besides `r`'s, as
/// [`Encoder::encode_with_raw`] takes them, sorted among them.
fn json_with(r: &Record, raw: &[(&str, &serde_json::value::RawValue)]) -> Vec<u8> {
    let time = rfc3339(r.time.unwrap_or_else(SystemTime::now));
    let span = r
        .trace
        .filter(TraceContext::is_valid)
        .map(|t| (hex(&t.trace_id), hex(&t.span_id), t.sampled));
    let mut entries: Entries = Vec::with_capacity(RESERVED.len() + r.attrs.len() + raw.len());
    entries.push((TIME.into(), V::Str(&time)));
    if let Some(s) = r.severity {
        entries.push((LEVEL.into(), V::Str(s.json())));
    }
    if let Some(body) = r.body.as_deref() {
        entries.push((MESSAGE.into(), V::Str(body)));
    }
    if let Some(scope) = &r.scope {
        entries.push((LOGGER.into(), V::Str(scope)));
    }
    if let Some((trace_id, span_id, sampled)) = &span {
        entries.push((TRACE_ID.into(), V::Str(trace_id)));
        entries.push((SPAN_ID.into(), V::Str(span_id)));
        if let Some(sampled) = sampled {
            entries.push((SAMPLED.into(), V::Bool(*sampled)));
        }
    }
    if let Some(service) = &r.service {
        entries.push((SERVICE.into(), V::Str(service)));
    }
    let fields = entries.len();
    let mut colliding = Vec::new();
    for (key, value) in &r.attrs {
        if RESERVED.contains(&key.as_str()) {
            colliding.push((key, value));
        } else {
            entries.push((key.as_str().into(), V::Json(value)));
        }
    }
    for (key, value) in raw {
        entries.push((Cow::Borrowed(*key), V::Raw(value)));
    }
    // A `raw.` name never collides: every name it could clash with is an
    // entry by then.
    let sort = !colliding.is_empty() || (!raw.is_empty() && !r.attrs.is_empty());
    for (key, value) in colliding {
        let key = keys::raw(key, |k| entries.iter().any(|(e, _)| e == k));
        entries.push((key.into(), V::Json(value)));
    }
    write(entries, fields, sort)
}

/// `r` with Cloud Logging's keys, those written for the record first, then
/// attributes sorted by name; its span as a Cloud Trace reference under
/// `project`, else as in the Encore log format. `exception.stacktrace` is
/// `stack_trace`. An attribute named like a key written for the record is
/// `raw.<key>`.
// TODO: also write `code.*` as `logging.googleapis.com/sourceLocation`.
fn gcp(mut r: Record, project: Option<&str>) -> Vec<u8> {
    let mut entries: Entries<'static> = Vec::with_capacity(8 + r.attrs.len());
    let time = rfc3339(r.time.unwrap_or_else(SystemTime::now));
    entries.push((TIME.into(), V::Owned(time.into())));
    if let Some(s) = r.severity {
        entries.push((GCP_SEVERITY.into(), V::Str(s.gcp())));
    }
    if let Some(body) = r.body.take() {
        entries.push((MESSAGE.into(), V::Owned(body.into())));
    }
    if let Some(scope) = r.scope.take() {
        entries.push((LOGGER.into(), V::Owned(scope.into())));
    }
    if let Some(t) = r.trace.filter(TraceContext::is_valid) {
        let (trace, span, sampled) = match project {
            Some(project) => (
                (
                    GCP_TRACE,
                    format!("projects/{project}/traces/{}", hex(&t.trace_id)),
                ),
                GCP_SPAN_ID,
                GCP_TRACE_SAMPLED,
            ),
            None => ((TRACE_ID, hex(&t.trace_id)), SPAN_ID, SAMPLED),
        };
        entries.push((trace.0.into(), V::Owned(trace.1.into())));
        entries.push((span.into(), V::Owned(hex(&t.span_id).into())));
        if let Some(s) = t.sampled {
            entries.push((sampled.into(), V::Bool(s)));
        }
    }
    if let Some(service) = r.service.take() {
        let labels = match r.attrs.remove(GCP_LABELS) {
            Some(Value::Object(mut labels)) => {
                labels.entry(SERVICE).or_insert(service.into());
                labels
            }
            other => {
                if let Some(other) = other {
                    r.attrs.insert(GCP_LABELS.into(), other);
                }
                serde_json::Map::from_iter([(SERVICE.into(), service.into())])
            }
        };
        entries.push((GCP_LABELS.into(), V::Owned(labels.into())));
    }
    let mut sort = false;
    if let Some(stack) = r.attrs.remove(EXCEPTION_STACKTRACE) {
        let key = if r.attrs.contains_key(GCP_STACK_TRACE) {
            EXCEPTION_STACKTRACE
        } else {
            sort = true;
            GCP_STACK_TRACE
        };
        r.attrs.insert(key.into(), stack);
    }
    let fields = entries.len();
    let mut raw = Vec::new();
    for (key, value) in r.attrs {
        if entries[..fields].iter().any(|(e, _)| *e == key) {
            raw.push((key, value));
        } else {
            entries.push((key.into(), V::Owned(value)));
        }
    }
    // A `raw.` name is never written, so every name it could clash with is
    // an entry by then.
    sort |= !raw.is_empty();
    for (key, value) in raw {
        let key = keys::raw(&key, |k| entries.iter().any(|(e, _)| e == k));
        entries.push((key.into(), V::Owned(value)));
    }
    write(entries, fields, sort)
}

/// RFC 3339 in UTC, with as many fractional digits as the time needs (up to
/// nanoseconds).
fn rfc3339(t: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
}

/// Lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[usize::from(b >> 4)] as char);
        out.push(DIGITS[usize::from(b & 0xf)] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, UNIX_EPOCH};

    use serde_json::json;

    use super::*;
    use crate::log_format::{EXCEPTION_MESSAGE, Severity};

    type Object = BTreeMap<String, Value>;

    pub(crate) fn record() -> Record {
        Record {
            time: Some(UNIX_EPOCH + Duration::from_millis(1_700_000_000_123)),
            severity: Some(Severity::Warn),
            body: Some("adding user".into()),
            scope: Some("users".into()),
            service: None,
            trace: Some(TraceContext {
                trace_id: [1; 16],
                span_id: [2; 8],
                sampled: Some(true),
            }),
            attrs: BTreeMap::from([
                ("user".into(), json!("grace")),
                ("n".into(), json!(3)),
                ("obj".into(), json!({"a": "AQID", "b": 1.5})),
                (EXCEPTION_MESSAGE.into(), json!("boom")),
                (EXCEPTION_STACKTRACE.into(), json!("main.run\n\tmain.go:42")),
            ]),
        }
    }

    fn encode(encoder: &Encoder, r: &Record) -> String {
        String::from_utf8(encoder.encode(r).unwrap()).unwrap()
    }

    fn object(encoder: &Encoder, r: &Record) -> Object {
        serde_json::from_slice(&encoder.encode(r).unwrap()).unwrap()
    }

    #[test]
    fn json_line() {
        let r = Record {
            service: Some("users".into()),
            ..record()
        };
        assert_eq!(
            encode(&Encoder::Json, &r),
            concat!(
                r#"{"time":"2023-11-14T22:13:20.123Z","level":"warn","message":"adding user","#,
                r#""logger":"users","trace_id":"01010101010101010101010101010101","#,
                r#""span_id":"0202020202020202","sampled":true,"service.name":"users","#,
                r#""exception.message":"boom","exception.stacktrace":"main.run\n\tmain.go:42","n":3,"#,
                r#""obj":{"a":"AQID","b":1.5},"user":"grace"}"#,
                "\n"
            )
        );
    }

    #[test]
    fn gcp_line_with_a_project() {
        let encoder = Encoder::Gcp {
            project: Some("acme".into()),
        };
        assert_eq!(
            encode(&encoder, &record()),
            concat!(
                r#"{"time":"2023-11-14T22:13:20.123Z","severity":"WARNING","#,
                r#""message":"adding user","logger":"users","#,
                r#""logging.googleapis.com/trace":"projects/acme/traces/01010101010101010101010101010101","#,
                r#""logging.googleapis.com/spanId":"0202020202020202","#,
                r#""logging.googleapis.com/trace_sampled":true,"exception.message":"boom","#,
                r#""n":3,"obj":{"a":"AQID","b":1.5},"stack_trace":"main.run\n\tmain.go:42","#,
                r#""user":"grace"}"#,
                "\n"
            )
        );
    }

    #[test]
    fn gcp_line_without_a_project() {
        let mut r = Record {
            service: Some("users".into()),
            ..record()
        };
        r.attrs.insert("severity".into(), json!("loud"));
        assert_eq!(
            encode(&Encoder::Gcp { project: None }, &r),
            concat!(
                r#"{"time":"2023-11-14T22:13:20.123Z","severity":"WARNING","#,
                r#""message":"adding user","logger":"users","#,
                r#""trace_id":"01010101010101010101010101010101","span_id":"0202020202020202","#,
                r#""sampled":true,"logging.googleapis.com/labels":{"service.name":"users"},"#,
                r#""exception.message":"boom","n":3,"obj":{"a":"AQID","b":1.5},"#,
                r#""raw.severity":"loud","stack_trace":"main.run\n\tmain.go:42","user":"grace"}"#,
                "\n"
            )
        );
    }

    #[test]
    fn time_keeps_its_precision() {
        let at = |nanos| Record {
            time: Some(UNIX_EPOCH + Duration::from_nanos(nanos)),
            ..Default::default()
        };
        for (nanos, want) in [
            (0, "1970-01-01T00:00:00Z"),
            (1_000_000, "1970-01-01T00:00:00.001Z"),
            (1_000, "1970-01-01T00:00:00.000001Z"),
            (1, "1970-01-01T00:00:00.000000001Z"),
        ] {
            assert_eq!(object(&Encoder::Json, &at(nanos))["time"], want);
        }
    }

    #[test]
    fn service_renders_per_encoder() {
        let r = Record {
            service: Some("billing".into()),
            ..record()
        };
        assert_eq!(object(&Encoder::Json, &r)[SERVICE], "billing");
        assert_eq!(
            object(&Encoder::Gcp { project: None }, &r)[GCP_LABELS],
            json!({"service.name": "billing"})
        );
        colored::control::set_override(false);
        assert!(encode(&Encoder::Pretty, &r).contains(" service.name=billing "));
    }

    #[test]
    fn unset_fields() {
        let r = Record {
            time: Some(UNIX_EPOCH),
            ..Default::default()
        };
        assert_eq!(
            encode(&Encoder::Json, &r),
            r#"{"time":"1970-01-01T00:00:00Z"}"#.to_owned() + "\n"
        );
    }

    #[test]
    fn an_invalid_span_is_not_written() {
        let r = Record {
            trace: Some(TraceContext {
                trace_id: [0; 16],
                span_id: [2; 8],
                sampled: None,
            }),
            ..record()
        };
        let got = object(&Encoder::Json, &r);
        assert!(!got.contains_key(TRACE_ID) && !got.contains_key(SPAN_ID));
    }

    #[test]
    fn an_attribute_named_like_a_reserved_key_is_its_field_when_valid() {
        let r = Record {
            attrs: BTreeMap::from([
                ("message".into(), json!("mine")),
                ("level".into(), json!("loud")),
                ("raw.level".into(), json!("taken")),
                ("logger".into(), json!(7)),
                ("trace_id".into(), json!("03".repeat(16))),
                ("span_id".into(), json!("t")),
                ("sampled".into(), json!(false)),
                ("service.name".into(), json!("own")),
                ("time".into(), json!("2024-05-01T12:00:00+02:00")),
                ("severity".into(), json!("loud")),
            ]),
            ..record()
        };
        let got = object(&Encoder::Json, &r);
        assert_eq!(got["message"], "mine");
        assert_eq!(got["level"], "warn");
        assert_eq!(got["raw.level"], "taken");
        assert_eq!(got["raw.raw.level"], "loud");
        assert_eq!(got["logger"], "users");
        assert_eq!(got["raw.logger"], 7);
        assert_eq!(got["trace_id"], "03".repeat(16));
        assert_eq!(got["span_id"], "0202020202020202");
        assert_eq!(got["raw.span_id"], "t");
        assert_eq!(got["sampled"], false);
        assert_eq!(got["service.name"], "own");
        assert_eq!(got["time"], "2024-05-01T10:00:00Z");
        assert_eq!(got["severity"], "loud", "not reserved");

        let got = object(&Encoder::Gcp { project: None }, &r);
        assert_eq!(got["severity"], "WARNING");
        assert_eq!(got["raw.severity"], "loud");
        assert_eq!(got["message"], "mine");
    }

    #[test]
    fn span_attributes_make_a_span_together() {
        let ids = [
            ("trace_id".to_owned(), json!("03".repeat(16))),
            ("span_id".to_owned(), json!("04".repeat(8))),
            ("sampled".to_owned(), json!(true)),
        ];
        let r = Record {
            trace: None,
            attrs: BTreeMap::from(ids.clone()),
            ..record()
        };
        let got = object(&Encoder::Json, &r);
        assert_eq!(got["trace_id"], "03".repeat(16));
        assert_eq!(got["span_id"], "04".repeat(8));
        assert_eq!(got["sampled"], true);

        let r = Record {
            trace: None,
            attrs: BTreeMap::from([ids[0].clone(), ids[2].clone()]),
            ..record()
        };
        let got = object(&Encoder::Json, &r);
        assert!(!got.contains_key("trace_id") && !got.contains_key("sampled"));
        assert_eq!(got["raw.trace_id"], "03".repeat(16));
        assert_eq!(got["raw.sampled"], true);
    }

    #[test]
    fn gcp_passes_through_cloud_logging_keys_it_does_not_write() {
        let r = Record {
            severity: None,
            service: Some("gateway".into()),
            attrs: BTreeMap::from([
                ("severity".into(), json!("ERROR")),
                (GCP_LABELS.into(), json!({"team": "b", SERVICE: "own"})),
            ]),
            ..Default::default()
        };
        let got = object(&Encoder::Gcp { project: None }, &r);
        assert_eq!(got["severity"], "ERROR");
        assert_eq!(got[GCP_LABELS], json!({"team": "b", SERVICE: "own"}));

        let r = Record {
            attrs: BTreeMap::from([(GCP_LABELS.into(), json!({"team": "b"}))]),
            ..r
        };
        let got = object(&Encoder::Gcp { project: None }, &r);
        assert_eq!(got[GCP_LABELS], json!({"team": "b", SERVICE: "gateway"}));
    }

    #[test]
    fn pretty_line() {
        colored::control::set_override(false);
        let line = encode(&Encoder::Pretty, &record());
        let (head, stack) = line.split_once('\n').unwrap();
        assert!(
            head.ends_with(
                r#" WRN users > adding user error=boom n=3 obj={"a":"AQID","b":1.5} user=grace"#
            ),
            "{head}"
        );
        assert_eq!(stack, "    main.run\n    \tmain.go:42\n");
    }

    #[test]
    fn off_prints_nothing() {
        assert_eq!(Encoder::Off.encode(&record()), None);
    }

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    #[test]
    fn gcp_project_from_env() {
        let gcp = || Encoder::Gcp { project: None };
        assert_eq!(gcp().with_env(env(&[])), Encoder::Gcp { project: None });
        assert_eq!(
            gcp().with_env(env(&[
                ("GOOGLE_CLOUD_PROJECT", "p1"),
                ("GCLOUD_PROJECT", "p2")
            ])),
            Encoder::Gcp {
                project: Some("p1".into())
            }
        );
        assert_eq!(
            gcp().with_env(env(&[("GCLOUD_PROJECT", "p2")])),
            Encoder::Gcp {
                project: Some("p2".into())
            }
        );
        assert_eq!(
            gcp().with_env(env(&[("GOOGLE_CLOUD_PROJECT", "")])),
            Encoder::Gcp { project: None }
        );
        assert_eq!(
            Encoder::Json.with_env(env(&[
                ("ENCORE_LOG_FORMAT", "gcp"),
                ("GOOGLE_CLOUD_PROJECT", "p1")
            ])),
            Encoder::Gcp {
                project: Some("p1".into())
            }
        );
    }

    #[test]
    fn env_overrides_the_encoder() {
        assert_eq!(Encoder::Pretty.with_env(env(&[])), Encoder::Pretty);
        for (format, want) in [
            ("json", Encoder::Json),
            ("gcp", Encoder::Gcp { project: None }),
            ("pretty", Encoder::Pretty),
            ("off", Encoder::Off),
        ] {
            assert_eq!(
                Encoder::Json.with_env(env(&[("ENCORE_LOG_FORMAT", format)])),
                want,
                "{format}"
            );
        }
        assert_eq!(
            Encoder::Pretty.with_env(env(&[("ENCORE_LOG_FORMAT", "console")])),
            Encoder::Pretty,
            "unknown formats are ignored"
        );
        assert_eq!(
            Encoder::Pretty.with_env(env(&[("ENCORE_LOG_FORMAT", "json"), ("ENCORE_NOLOG", "1")])),
            Encoder::Off,
            "ENCORE_NOLOG wins"
        );
        assert_eq!(
            Encoder::Pretty.with_env(env(&[("ENCORE_NOLOG", "")])),
            Encoder::Pretty,
            "an empty ENCORE_NOLOG is unset"
        );
    }

    /// `line` parsed, labeled `gateway`, and encoded again, as an object.
    fn reencoded(encoder: &Encoder, line: &[u8]) -> Object {
        let mut r = crate::log_format::parse(line).into_record();
        r.service = Some("gateway".into());
        object(encoder, &r)
    }

    #[test]
    fn a_line_reencodes_as_itself() {
        let line = br#"{"time":"2024-05-01T12:00:00Z","level":"info","message":"request completed","status":200}"#;
        let mut want: Object = serde_json::from_slice(line).unwrap();
        want.insert(SERVICE.into(), json!("gateway"));
        assert_eq!(reencoded(&Encoder::Json, line), want);
    }

    #[test]
    fn a_raw_line_is_its_message() {
        for encoder in [Encoder::Json, Encoder::Gcp { project: None }] {
            let got = reencoded(&encoder, b"panic: boom");
            assert_eq!(got["message"], "panic: boom", "{encoder:?}");
            for key in ["level", "severity"] {
                assert!(!got.contains_key(key), "{encoder:?}: {key}");
            }
        }
    }

    #[test]
    fn pretty_leaves_an_unset_severity_blank() {
        colored::control::set_override(false);
        let r = crate::log_format::parse(b"panic: boom").into_record();
        assert!(encode(&Encoder::Pretty, &r).ends_with("M     panic: boom\n"));
    }

    #[test]
    fn pretty_prints_a_service_attribute_once() {
        colored::control::set_override(false);
        let r = Record {
            service: Some("billing".into()),
            attrs: BTreeMap::from([(SERVICE.into(), json!("own"))]),
            ..Default::default()
        };
        let line = encode(&Encoder::Pretty, &r);
        assert_eq!(line.matches("service.name=").count(), 1, "{line}");
        assert!(line.contains("service.name=own"), "{line}");
    }

    #[cfg(feature = "runtime-config")]
    #[test]
    fn encoder_per_cloud() {
        assert_eq!(
            Encoder::for_cloud(Cloud::Gcp),
            Encoder::Gcp { project: None }
        );
        for cloud in [
            Cloud::Local,
            Cloud::Unspecified,
            Cloud::Encore,
            Cloud::Aws,
            Cloud::Azure,
        ] {
            assert_eq!(Encoder::for_cloud(cloud), Encoder::Json, "{cloud:?}");
        }
    }
}
