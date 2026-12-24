//! Values: what a row's columns decode to, and what parameters and inserted
//! rows are made of.

use std::fmt::Write as _;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use chrono::{DateTime, NaiveDate, Utc};
use uuid::Uuid;

/// One ClickHouse value. See the design's type table for which column types
/// decode to which variant.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    /// `Int8`–`Int64` (and `Interval*`).
    Int(i64),
    /// `UInt8`–`UInt64`.
    UInt(u64),
    Int128(i128),
    UInt128(u128),
    /// `Int256`/`UInt256`, as decimal text.
    BigInt(String),
    Float32(f32),
    Float64(f64),
    /// A decimal's exact text, such as `"-12.30"`.
    Decimal(String),
    /// `String` and `FixedString`: bytes, not necessarily UTF-8.
    String(Vec<u8>),
    Uuid(Uuid),
    /// `Date`/`Date32`: days since 1970-01-01.
    Date(i32),
    /// `DateTime`: seconds since the epoch, and the column's time zone.
    DateTime {
        secs: i64,
        tz: Option<Arc<str>>,
    },
    /// `DateTime64(precision)`: ticks of 10^-precision seconds since the epoch.
    DateTime64 {
        ticks: i64,
        precision: u8,
        tz: Option<Arc<str>>,
    },
    /// `Time`: seconds.
    Time(i64),
    /// `Time64(precision)`: ticks of 10^-precision seconds.
    Time64 {
        ticks: i64,
        precision: u8,
    },
    /// An enum's name.
    Enum(String),
    Ipv4(Ipv4Addr),
    Ipv6(Ipv6Addr),
    Array(Vec<Value>),
    Tuple(Vec<Value>),
    Map(Vec<(Value, Value)>),
    /// A `JSON` column's text.
    Json(String),
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::String(s.as_bytes().to_vec())
    }
}
impl From<String> for Value {
    fn from(s: String) -> Self {
        Value::String(s.into_bytes())
    }
}
impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}
impl From<i64> for Value {
    fn from(i: i64) -> Self {
        Value::Int(i)
    }
}
impl From<u64> for Value {
    fn from(i: u64) -> Self {
        Value::UInt(i)
    }
}
impl From<f64> for Value {
    fn from(f: f64) -> Self {
        Value::Float64(f)
    }
}
impl From<Uuid> for Value {
    fn from(u: Uuid) -> Self {
        Value::Uuid(u)
    }
}
impl From<DateTime<Utc>> for Value {
    fn from(t: DateTime<Utc>) -> Self {
        Value::timestamp_micros(t.timestamp_micros())
    }
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(o: Option<T>) -> Self {
        o.map_or(Value::Null, Into::into)
    }
}
impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(v: Vec<T>) -> Self {
        Value::Array(v.into_iter().map(Into::into).collect())
    }
}

const UNIX_EPOCH_DAYS_FROM_CE: i32 = 719_163;

impl Value {
    /// A UTC timestamp in microseconds, as SDKs pass their time values.
    pub fn timestamp_micros(micros: i64) -> Value {
        Value::DateTime64 {
            ticks: micros,
            precision: 6,
            tz: Some(Arc::from("UTC")),
        }
    }

    /// A calendar date.
    pub fn date(d: NaiveDate) -> Value {
        Value::Date(d.num_days_from_ce_compat() - UNIX_EPOCH_DAYS_FROM_CE)
    }

    /// The date of a `Date` value.
    pub fn as_naive_date(days: i32) -> Option<NaiveDate> {
        NaiveDate::from_num_days_from_ce_opt(days.checked_add(UNIX_EPOCH_DAYS_FROM_CE)?)
    }

    /// Seconds and nanoseconds since the epoch of a `DateTime`/`DateTime64`.
    pub fn epoch(&self) -> Option<(i64, u32)> {
        match self {
            Value::DateTime { secs, .. } => Some((*secs, 0)),
            Value::DateTime64 {
                ticks, precision, ..
            } => {
                let scale = 10i64.checked_pow(u32::from(*precision))?;
                let secs = ticks.div_euclid(scale);
                let frac = ticks.rem_euclid(scale);
                let nanos = if *precision <= 9 {
                    frac * 10i64.pow(9 - u32::from(*precision))
                } else {
                    frac / 10i64.pow(u32::from(*precision) - 9)
                };
                Some((secs, nanos as u32))
            }
            _ => None,
        }
    }

    /// The value as the text of a query parameter (`param_<name>`), which
    /// ClickHouse parses as its declared type in the Escaped format.
    pub fn to_param_text(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write_param(&mut out, true);
        out
    }

    fn write_param(&self, out: &mut Vec<u8>, top: bool) {
        match self {
            Value::Null => out.extend_from_slice(if top { b"\\N" } else { b"NULL" }),
            Value::String(b) => {
                if top {
                    escape_tsv(out, b)
                } else {
                    quote(out, b)
                }
            }
            Value::Enum(s) | Value::Json(s) => {
                if top {
                    escape_tsv(out, s.as_bytes())
                } else {
                    quote(out, s.as_bytes())
                }
            }
            Value::Array(items) => {
                out.push(b'[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    v.write_param(out, false);
                }
                out.push(b']');
            }
            Value::Tuple(items) => {
                out.push(b'(');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    v.write_param(out, false);
                }
                out.push(b')');
            }
            Value::Map(entries) => {
                out.push(b'{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    k.write_param(out, false);
                    out.push(b':');
                    v.write_param(out, false);
                }
                out.push(b'}');
            }
            other => {
                // Scalars with a plain text form, quoted inside composites
                // where ClickHouse expects a quoted form.
                let text = other.scalar_text();
                let quoted = !top && other.needs_quotes();
                if quoted {
                    quote(out, text.as_bytes());
                } else {
                    out.extend_from_slice(text.as_bytes());
                }
            }
        }
    }

    fn needs_quotes(&self) -> bool {
        matches!(
            self,
            Value::Uuid(_)
                | Value::Date(_)
                | Value::DateTime { .. }
                | Value::DateTime64 { .. }
                | Value::Time(_)
                | Value::Time64 { .. }
                | Value::Ipv4(_)
                | Value::Ipv6(_)
        )
    }

    /// The text of a scalar, as ClickHouse reads it for its type.
    fn scalar_text(&self) -> String {
        match self {
            Value::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Value::Int(i) => i.to_string(),
            Value::UInt(i) => i.to_string(),
            Value::Int128(i) => i.to_string(),
            Value::UInt128(i) => i.to_string(),
            Value::BigInt(s) | Value::Decimal(s) => s.clone(),
            Value::Float32(f) => float_text(f64::from(*f)),
            Value::Float64(f) => float_text(*f),
            Value::Uuid(u) => u.hyphenated().to_string(),
            Value::Date(d) => match Value::as_naive_date(*d) {
                Some(d) => d.format("%Y-%m-%d").to_string(),
                None => d.to_string(),
            },
            Value::DateTime { .. } | Value::DateTime64 { .. } => self.timestamp_text(),
            Value::Time(s) => time_text(i128::from(*s), 0),
            Value::Time64 { ticks, precision } => time_text(i128::from(*ticks), *precision),
            Value::Ipv4(ip) => ip.to_string(),
            Value::Ipv6(ip) => ip.to_string(),
            Value::Null => "NULL".to_string(),
            Value::String(b) => String::from_utf8_lossy(b).into_owned(),
            Value::Enum(s) | Value::Json(s) => s.clone(),
            Value::Array(_) | Value::Tuple(_) | Value::Map(_) => {
                String::from_utf8_lossy(&self.to_param_text()).into_owned()
            }
        }
    }

    /// A timestamp as Unix seconds with a fraction, which ClickHouse reads the
    /// same whatever the column's or server's time zone, before 1970 too
    /// (`-1.5`).
    fn timestamp_text(&self) -> String {
        match self {
            Value::DateTime { secs, .. } => secs.to_string(),
            Value::DateTime64 {
                ticks, precision, ..
            } => fixed_point(*ticks, *precision),
            _ => unreachable!(),
        }
    }

    /// The value as JSON for a `JSONEachRow` insert.
    pub fn write_json(&self, out: &mut String) {
        match self {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Int(i) => {
                let _ = write!(out, "{i}");
            }
            Value::UInt(i) => {
                let _ = write!(out, "{i}");
            }
            Value::Int128(i) => {
                let _ = write!(out, "{i}");
            }
            Value::UInt128(i) => {
                let _ = write!(out, "{i}");
            }
            Value::BigInt(s) => out.push_str(s),
            Value::Float32(f) => json_float(out, f64::from(*f)),
            Value::Float64(f) => json_float(out, *f),
            Value::Decimal(s) => json_string(out, s),
            Value::String(b) => json_string(out, &String::from_utf8_lossy(b)),
            Value::Enum(s) => json_string(out, s),
            Value::Json(s) => out.push_str(s),
            Value::Array(items) | Value::Tuple(items) => {
                out.push('[');
                for (i, v) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    v.write_json(out);
                }
                out.push(']');
            }
            // ISO 8601 in UTC: inserts read timestamps with
            // `date_time_input_format = best_effort`, which takes it whatever
            // the column's zone, before 1970 too.
            Value::DateTime { .. } | Value::DateTime64 { .. } => {
                let text = self.calendar_text().replacen(' ', "T", 1) + "Z";
                json_string(out, &text);
            }
            Value::Map(entries) => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    let key = match k {
                        Value::String(b) => String::from_utf8_lossy(b).into_owned(),
                        other => other.scalar_text(),
                    };
                    json_string(out, &key);
                    out.push(':');
                    v.write_json(out);
                }
                out.push('}');
            }
            other => json_string(out, &other.scalar_text()),
        }
    }

    /// The value as display text, for tables in tools: strings unquoted,
    /// composites in ClickHouse's own literal syntax.
    pub fn display_text(&self) -> String {
        match self {
            Value::Null => "NULL".to_string(),
            Value::DateTime { .. } | Value::DateTime64 { .. } => self.calendar_text(),
            Value::Array(_) | Value::Tuple(_) | Value::Map(_) => {
                let mut out = Vec::new();
                self.write_param(&mut out, false);
                String::from_utf8_lossy(&out).into_owned()
            }
            other => other.scalar_text(),
        }
    }

    /// A timestamp as calendar text in UTC, with the column's precision.
    pub fn calendar_text(&self) -> String {
        let precision = match self {
            Value::DateTime64 { precision, .. } => *precision,
            _ => 0,
        };
        let Some((secs, nanos)) = self.epoch() else {
            return self.scalar_text();
        };
        match DateTime::<Utc>::from_timestamp(secs, nanos) {
            Some(t) if precision == 0 => t.format("%Y-%m-%d %H:%M:%S").to_string(),
            Some(t) => {
                let frac = format!("{:09}", nanos);
                let digits = usize::from(precision.min(9));
                format!("{}.{}", t.format("%Y-%m-%d %H:%M:%S"), &frac[..digits])
            }
            None => secs.to_string(),
        }
    }

    /// The value as JSON for tools and the explorer: like an insert's, but
    /// timestamps as calendar text and 64-bit and wider integers as strings
    /// when they don't fit a double exactly.
    pub fn to_display_json(&self) -> serde_json::Value {
        use serde_json::Value as J;
        const SAFE: u64 = 1 << 53;
        match self {
            Value::Null => J::Null,
            Value::Bool(b) => J::Bool(*b),
            Value::Int(i) if i.unsigned_abs() <= SAFE => J::from(*i),
            Value::UInt(i) if *i <= SAFE => J::from(*i),
            Value::Float32(f) => serde_json::Number::from_f64(f64::from(*f))
                .map(J::Number)
                .unwrap_or_else(|| J::String(float_text(f64::from(*f)))),
            Value::Float64(f) => serde_json::Number::from_f64(*f)
                .map(J::Number)
                .unwrap_or_else(|| J::String(float_text(*f))),
            Value::Json(s) => serde_json::from_str(s).unwrap_or_else(|_| J::String(s.clone())),
            Value::Array(items) | Value::Tuple(items) => {
                J::Array(items.iter().map(Value::to_display_json).collect())
            }
            Value::Map(entries) => J::Object(
                entries
                    .iter()
                    .map(|(k, v)| (k.display_text(), v.to_display_json()))
                    .collect(),
            ),
            other => J::String(other.display_text()),
        }
    }
}

trait CeDays {
    fn num_days_from_ce_compat(&self) -> i32;
}
impl CeDays for NaiveDate {
    fn num_days_from_ce_compat(&self) -> i32 {
        use chrono::Datelike;
        self.num_days_from_ce()
    }
}

/// A time of day or duration as ClickHouse's `Time` text,
/// `[-]HH:MM:SS[.fraction]`: it doesn't read a plain number of seconds.
fn time_text(ticks: i128, precision: u8) -> String {
    let scale = 10i128.pow(u32::from(precision));
    let sign = if ticks < 0 { "-" } else { "" };
    let abs = ticks.abs();
    let secs = abs / scale;
    let frac = abs % scale;
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if precision == 0 {
        format!("{sign}{h:02}:{m:02}:{s:02}")
    } else {
        format!(
            "{sign}{h:02}:{m:02}:{s:02}.{frac:0width$}",
            width = usize::from(precision)
        )
    }
}

/// `ticks` as a fixed-point number with `precision` fraction digits.
fn fixed_point(ticks: i64, precision: u8) -> String {
    if precision == 0 {
        return ticks.to_string();
    }
    let scale = 10u128.pow(u32::from(precision));
    let abs = u128::from(ticks.unsigned_abs());
    let sign = if ticks < 0 { "-" } else { "" };
    format!(
        "{sign}{}.{:0width$}",
        abs / scale,
        abs % scale,
        width = usize::from(precision)
    )
}

fn float_text(f: f64) -> String {
    if f.is_nan() {
        "nan".to_string()
    } else if f.is_infinite() {
        if f > 0.0 { "inf" } else { "-inf" }.to_string()
    } else {
        // Rust's shortest round-trip form.
        format!("{f:?}")
    }
}

fn json_float(out: &mut String, f: f64) {
    if f.is_finite() {
        let _ = write!(out, "{f:?}");
    } else {
        json_string(out, &float_text(f));
    }
}

fn json_string(out: &mut String, s: &str) {
    out.push_str(&serde_json::Value::String(s.to_string()).to_string());
}

/// The Escaped format's escapes, for a top-level string parameter.
fn escape_tsv(out: &mut Vec<u8>, b: &[u8]) {
    for &c in b {
        match c {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            0 => out.extend_from_slice(b"\\0"),
            8 => out.extend_from_slice(b"\\b"),
            12 => out.extend_from_slice(b"\\f"),
            c => out.push(c),
        }
    }
}

/// A single-quoted string literal, for strings inside composites.
fn quote(out: &mut Vec<u8>, b: &[u8]) {
    out.push(b'\'');
    for &c in b {
        match c {
            b'\'' => out.extend_from_slice(b"\\'"),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            0 => out.extend_from_slice(b"\\0"),
            c => out.push(c),
        }
    }
    out.push(b'\'');
}

/// The ClickHouse type a value is bound as when its query doesn't name one:
/// a TS tagged template's `${value}`, for one.
pub fn infer_type(v: &Value) -> String {
    match v {
        Value::Null => "Nullable(String)".into(),
        Value::Bool(_) => "Bool".into(),
        Value::Int(_) => "Int64".into(),
        Value::UInt(_) => "UInt64".into(),
        Value::Int128(_) => "Int128".into(),
        Value::UInt128(_) => "UInt128".into(),
        Value::BigInt(s) if s.starts_with('-') => "Int256".into(),
        Value::BigInt(_) => "UInt256".into(),
        Value::Float32(_) => "Float32".into(),
        Value::Float64(_) => "Float64".into(),
        Value::Decimal(_) => format!("Decimal(76, {})", decimal_scale(v)),
        Value::String(_) | Value::Json(_) | Value::Enum(_) => "String".into(),
        Value::Uuid(_) => "UUID".into(),
        Value::Date(_) => "Date32".into(),
        Value::DateTime { tz, .. } => match tz {
            Some(tz) => format!("DateTime('{}')", tz.replace('\'', "\\'")),
            None => "DateTime".into(),
        },
        Value::DateTime64 { precision, tz, .. } => match tz {
            Some(tz) => format!("DateTime64({precision}, '{}')", tz.replace('\'', "\\'")),
            None => format!("DateTime64({precision})"),
        },
        Value::Time(_) => "Time".into(),
        Value::Time64 { precision, .. } => format!("Time64({precision})"),
        Value::Ipv4(_) => "IPv4".into(),
        Value::Ipv6(_) => "IPv6".into(),
        Value::Array(items) => {
            let elem = element_type(&mut items.iter());
            format!("Array({elem})")
        }
        Value::Tuple(items) => {
            let parts: Vec<String> = items.iter().map(infer_type).collect();
            format!("Tuple({})", parts.join(", "))
        }
        Value::Map(entries) => {
            let k = element_type(&mut entries.iter().map(|(k, _)| k));
            let v = element_type(&mut entries.iter().map(|(_, v)| v));
            format!("Map({k}, {v})")
        }
    }
}

/// The type of a list's elements: the first non-null one's, nullable when
/// any is null. All of them say what is in a type that holds others, and what
/// scale a decimal has: ClickHouse drops the digits a smaller one can't hold.
fn element_type(items: &mut dyn Iterator<Item = &Value>) -> String {
    let mut nullable = false;
    let mut present = Vec::with_capacity(items.size_hint().0);
    for v in items {
        if matches!(v, Value::Null) {
            nullable = true;
        } else {
            present.push(v);
        }
    }
    let ty = match present.first() {
        None => return "Nullable(String)".into(),
        Some(Value::Decimal(_)) => {
            let scale = present.iter().map(|v| decimal_scale(v)).max().unwrap_or(0);
            format!("Decimal(76, {scale})")
        }
        Some(Value::Array(_)) => {
            let elem = element_type(&mut present.iter().flat_map(|v| match v {
                Value::Array(items) => items.as_slice(),
                _ => &[],
            }));
            format!("Array({elem})")
        }
        Some(Value::Map(_)) => {
            let entries = || {
                present.iter().flat_map(|v| match v {
                    Value::Map(entries) => entries.as_slice(),
                    _ => &[],
                })
            };
            let k = element_type(&mut entries().map(|(k, _)| k));
            let v = element_type(&mut entries().map(|(_, v)| v));
            format!("Map({k}, {v})")
        }
        Some(v) => infer_type(v),
    };
    if nullable && can_be_nullable(&ty) {
        format!("Nullable({ty})")
    } else {
        ty
    }
}

/// The digits a decimal has after its point, up to the most ClickHouse keeps.
fn decimal_scale(v: &Value) -> usize {
    match v {
        Value::Decimal(s) => s.split_once('.').map_or(0, |(_, f)| f.len()).min(76),
        _ => 0,
    }
}

/// ClickHouse refuses `Nullable` around composites.
fn can_be_nullable(t: &str) -> bool {
    !(t.starts_with("Array(") || t.starts_with("Map(") || t.starts_with("Tuple("))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(v: &Value) -> String {
        String::from_utf8(v.to_param_text()).unwrap()
    }

    #[test]
    fn param_text() {
        assert_eq!(text(&Value::from("a\tb\\c'")), "a\\tb\\\\c'");
        assert_eq!(text(&Value::from(vec!["a'b", "c"])), "['a\\'b','c']");
        assert_eq!(text(&Value::Null), "\\N");
        assert_eq!(
            text(&Value::Array(vec![Value::Int(1), Value::Null])),
            "[1,NULL]"
        );
        assert_eq!(
            text(&Value::timestamp_micros(1_700_000_000_123_456)),
            "1700000000.123456"
        );
        assert_eq!(
            text(&Value::Array(vec![Value::timestamp_micros(1_000_000)])),
            "['1.000000']"
        );
        assert_eq!(text(&Value::timestamp_micros(-1_500_000)), "-1.500000");
        assert_eq!(text(&Value::Time(-3601)), "-01:00:01");
        assert_eq!(
            text(&Value::Time64 {
                ticks: 360_001_500,
                precision: 3
            }),
            "100:00:01.500"
        );
        assert_eq!(text(&Value::Date(0)), "1970-01-01");
        assert_eq!(
            text(&Value::Map(vec![(Value::from("k"), Value::Int(2))])),
            "{'k':2}"
        );
        assert_eq!(
            text(&Value::Tuple(vec![Value::Int(1), Value::from("x")])),
            "(1,'x')"
        );
        assert_eq!(text(&Value::Float64(0.5)), "0.5");
        assert_eq!(text(&Value::Float64(f64::NAN)), "nan");
    }

    #[test]
    fn inferred_types() {
        assert_eq!(infer_type(&Value::from("x")), "String");
        assert_eq!(infer_type(&Value::Int(1)), "Int64");
        assert_eq!(
            infer_type(&Value::Array(vec![Value::Null, Value::Int(1)])),
            "Array(Nullable(Int64))"
        );
        assert_eq!(infer_type(&Value::Array(vec![])), "Array(Nullable(String))");
        assert_eq!(
            infer_type(&Value::timestamp_micros(0)),
            "DateTime64(6, 'UTC')"
        );
        assert_eq!(
            infer_type(&Value::Decimal("1.250".into())),
            "Decimal(76, 3)"
        );
        assert_eq!(
            infer_type(&Value::Map(vec![(
                Value::from("a"),
                Value::Array(vec![Value::Int(1)])
            )])),
            "Map(String, Array(Int64))"
        );
    }

    #[test]
    fn inferred_element_types() {
        let list = |vs: &[Value]| Value::Array(vs.to_vec());
        let dec = |s: &str| Value::Decimal(s.into());

        // The scale that holds every element, however deep.
        let mixed = list(&[dec("10"), Value::Null, dec("19.99"), dec("0.5")]);
        assert_eq!(infer_type(&mixed), "Array(Nullable(Decimal(76, 2)))");
        let nested = list(&[list(&[dec("1.5")]), list(&[]), list(&[dec("1.255")])]);
        assert_eq!(infer_type(&nested), "Array(Array(Decimal(76, 3)))");
        let map = Value::Map(vec![
            (Value::from("a"), dec("10")),
            (Value::from("b"), dec("19.99")),
        ]);
        assert_eq!(infer_type(&map), "Map(String, Decimal(76, 2))");
        assert_eq!(
            infer_type(&list(&[Value::Map(vec![]), map])),
            "Array(Map(String, Decimal(76, 2)))"
        );

        // An empty or null-free first list doesn't speak for the others.
        assert_eq!(
            infer_type(&list(&[list(&[]), list(&[Value::Int(1)])])),
            "Array(Array(Int64))"
        );
        assert_eq!(
            infer_type(&list(&[list(&[Value::Int(1)]), list(&[Value::Null])])),
            "Array(Array(Nullable(Int64)))"
        );
    }

    #[test]
    fn json() {
        let mut s = String::new();
        Value::Tuple(vec![
            Value::UInt(u64::MAX),
            Value::Decimal("1.5".into()),
            Value::from("a\"b"),
            Value::timestamp_micros(2_500_000),
            Value::Json("{\"x\":1}".into()),
        ])
        .write_json(&mut s);
        assert_eq!(
            s,
            "[18446744073709551615,\"1.5\",\"a\\\"b\",\"1970-01-01T00:00:02.500000Z\",{\"x\":1}]"
        );
    }

    #[test]
    fn epoch_and_calendar() {
        let v = Value::DateTime64 {
            ticks: -1,
            precision: 3,
            tz: None,
        };
        assert_eq!(v.epoch(), Some((-1, 999_000_000)));
        assert_eq!(v.calendar_text(), "1969-12-31 23:59:59.999");
        assert_eq!(
            Value::as_naive_date(19_000).unwrap().to_string(),
            "2022-01-08"
        );
    }
}
