use anyhow::Context;
use bytes::{BufMut, BytesMut};
use serde::Serialize;
use std::{error::Error, str::FromStr};
use tokio_postgres::types::{Format, FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};
use tokio_postgres::{Column, ResultFormat};
use uuid::Uuid;

use crate::api::{DateTime, Decimal, PValue};

#[derive(Debug)]
pub enum RowValue {
    PVal(PValue),
    Bytes(Vec<u8>),
    Uuid(uuid::Uuid),
    Inet(cidr::IpInet),
    Cidr(cidr::IpCidr),
    /// A `timestamp` (without time zone). Kept apart from
    /// [`PValue::DateTime`], which is a point in time, so SDKs can surface it
    /// as the wall-clock value it is (a naive `datetime` in Python).
    Timestamp(chrono::NaiveDateTime),
    /// A `date`. `PValue` would make it a string.
    Date(chrono::NaiveDate),
    /// A `time` (without time zone). `PValue` would make it a string.
    Time(chrono::NaiveTime),
    /// A PostgreSQL array, decoded element-wise so elements keep the same
    /// representation the scalar column type would have: `bytea[]` yields
    /// [`RowValue::Bytes`], `uuid[]` yields [`RowValue::Uuid`].
    ///
    /// Arrays cannot go through [`PValue`] instead. `PValue` is the JSON-shaped
    /// value type, and `bytea`/`uuid` have no JSON form — which is why it has no
    /// decoding for them, and why `bytea[]`/`uuid[]` used to be accepted by
    /// `accepts` and then fail in `from_sql`.
    Array(Vec<RowValue>),
    /// An `interval`, as Postgres holds it: its months, days and microseconds
    /// apart, since a month has no fixed number of days, nor a day (across a
    /// change of DST) of microseconds.
    Interval {
        months: i32,
        days: i32,
        micros: i64,
    },
}

fn is_pgvector(ty: &Type) -> bool {
    ty.name() == "vector"
}

/// The `citext` extension's case-insensitive text, whose values travel as
/// `text`'s do.
fn is_citext(ty: &Type) -> bool {
    ty.name() == "citext"
}

/// The type a domain is over, through domains over domains; any other type
/// itself. A domain's values travel as its base type's do.
fn base_type(ty: &Type) -> &Type {
    match ty.kind() {
        Kind::Domain(base) => base_type(base),
        _ => ty,
    }
}

/// Whether [`RowValue`] decodes and encodes values of `ty` in binary. A
/// column of any other type comes back as the server's text for it (see
/// [`result_formats`]), and a parameter of one takes a string, which goes as
/// text for the server to parse.
pub(crate) fn decodes(ty: &Type) -> bool {
    <RowValue as FromSql>::accepts(ty)
}

/// The formats to ask for a statement's result columns in: binary for the
/// types [`RowValue`] decodes, text for the rest. `None` when it decodes them
/// all, so that a query asks for binary, as one always did.
pub(crate) fn result_formats(columns: &[Column]) -> Option<Vec<ResultFormat>> {
    formats_for(columns.iter().map(Column::type_))
}

/// [`result_formats`], for columns of `types`.
fn formats_for<'a>(types: impl Iterator<Item = &'a Type> + Clone) -> Option<Vec<ResultFormat>> {
    if types.clone().all(decodes) {
        return None;
    }
    Some(
        types
            .map(|ty| match decodes(ty) {
                true => ResultFormat::Binary,
                false => ResultFormat::Text,
            })
            .collect(),
    )
}

/// The value of a column of type `ty` that came in text: the server's text
/// form, as a string. An array's is a [`RowValue::Array`] of its elements'
/// strings (and `NULL`s), arrays within it for each further dimension.
pub(crate) fn from_text(ty: &Type, raw: Option<&[u8]>) -> Result<RowValue, String> {
    let Some(raw) = raw else {
        return Ok(RowValue::PVal(PValue::Null));
    };
    let text = std::str::from_utf8(raw).map_err(|e| e.to_string())?;
    match base_type(ty).kind() {
        Kind::Array(elem) => parse_array(text, array_delimiter(elem)),
        _ => Ok(RowValue::PVal(PValue::String(text.to_string()))),
    }
}

/// What separates the elements of an array of `elem`s in its text form:
/// `pg_type.typdelim`, a comma for every built-in type but `box`.
fn array_delimiter(elem: &Type) -> char {
    if *base_type(elem) == Type::BOX {
        ';'
    } else {
        ','
    }
}

/// Parses an array's text form (`{a,"b c",NULL}`, `{{1,2},{3,4}}`, or with
/// its bounds, `[0:1]={a,b}`) into a [`RowValue::Array`] of strings.
fn parse_array(text: &str, delimiter: char) -> Result<RowValue, String> {
    // Bounds other than the default come first, up to an `=`.
    let body = match text.strip_prefix('[') {
        Some(_) => text
            .split_once('=')
            .map(|(_, body)| body)
            .ok_or_else(|| format!("malformed array: {text}"))?,
        None => text,
    };
    let mut chars = body.trim_start().chars().peekable();
    if chars.next() != Some('{') {
        return Err(format!("malformed array: {text}"));
    }
    let value = parse_array_items(&mut chars, delimiter)
        .ok_or_else(|| format!("malformed array: {text}"))?;
    if chars.any(|c| !c.is_whitespace()) {
        return Err(format!("malformed array: {text}"));
    }
    Ok(value)
}

/// Parses the items of an array after its `{`, through its `}`.
fn parse_array_items(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    delimiter: char,
) -> Option<RowValue> {
    let mut items = Vec::new();
    loop {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        match chars.peek()? {
            '}' if items.is_empty() => {
                chars.next();
                return Some(RowValue::Array(items));
            }
            '{' => {
                chars.next();
                items.push(parse_array_items(chars, delimiter)?);
            }
            '"' => {
                chars.next();
                let mut item = String::new();
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => item.push(chars.next()?),
                        c => item.push(c),
                    }
                }
                items.push(RowValue::PVal(PValue::String(item)));
            }
            _ => {
                // Unquoted: up to the delimiter or the end, without the
                // whitespace around it. Only an unquoted NULL is a null.
                let mut item = String::new();
                let mut escaped = false;
                let mut trailing_space = 0;
                while let Some(&c) = chars.peek() {
                    if c == delimiter || c == '}' {
                        break;
                    }
                    chars.next();
                    if c == '\\' {
                        item.push(chars.next()?);
                        escaped = true;
                        trailing_space = 0;
                    } else {
                        item.push(c);
                        trailing_space = if c.is_whitespace() {
                            trailing_space + c.len_utf8()
                        } else {
                            0
                        };
                    }
                }
                item.truncate(item.len() - trailing_space);
                items.push(RowValue::PVal(
                    if !escaped && item.eq_ignore_ascii_case("NULL") {
                        PValue::Null
                    } else {
                        PValue::String(item)
                    },
                ));
            }
        }
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        match chars.next()? {
            '}' => return Some(RowValue::Array(items)),
            c if c == delimiter => {}
            _ => return None,
        }
    }
}

/// Whether a string bound to a parameter of type `ty` (a domain's base type)
/// goes as text, for the server to parse: for a type [`RowValue`] has no
/// encoding of, and for `interval`, which the server parses in all its forms
/// (`1 day 02:00`, ISO 8601's `P1DT2H`, …).
fn string_as_text(ty: &Type) -> bool {
    *ty == Type::INTERVAL || !decodes(ty)
}

/// Whether `items` bound to a parameter of type `ty` (a domain's base type)
/// go as an array's text form: they are strings, nulls, or arrays of them,
/// and the array's elements are strings that go as text.
fn array_as_text(ty: &Type, items: &[PValue]) -> bool {
    fn text_items(items: &[PValue]) -> bool {
        items.iter().all(|item| match item {
            PValue::Null | PValue::String(_) => true,
            PValue::Array(items) => text_items(items),
            _ => false,
        })
    }
    matches!(ty.kind(), Kind::Array(elem) if string_as_text(base_type(elem))) && text_items(items)
}

/// Writes `items` as an array's text form, every string quoted.
fn write_array_text(items: &[PValue], delimiter: char, out: &mut BytesMut) {
    out.put_u8(b'{');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            let mut buf = [0; 4];
            out.put_slice(delimiter.encode_utf8(&mut buf).as_bytes());
        }
        match item {
            PValue::String(s) => {
                out.put_u8(b'"');
                for c in s.chars() {
                    if c == '"' || c == '\\' {
                        out.put_u8(b'\\');
                    }
                    let mut buf = [0; 4];
                    out.put_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                out.put_u8(b'"');
            }
            PValue::Array(items) => write_array_text(items, delimiter, out),
            _ => out.put_slice(b"NULL"),
        }
    }
    out.put_u8(b'}');
}

/// An `interval` in ISO 8601's form, as Postgres writes one with
/// `IntervalStyle` `iso_8601`: `P1Y2M3DT4H5M6.5S`, `PT0S`, and each part
/// with its own sign where they differ (`P1M-2D`), which ISO 8601 itself
/// can't say. Postgres 17's infinite intervals are `infinity` and
/// `-infinity`, as Postgres writes them.
pub fn interval_iso8601(months: i32, days: i32, micros: i64) -> String {
    use std::fmt::Write as _;

    const MICROS_PER_MINUTE: i64 = 60_000_000;
    const MICROS_PER_HOUR: i64 = 60 * MICROS_PER_MINUTE;

    match (months, days, micros) {
        (0, 0, 0) => return "PT0S".to_owned(),
        (i32::MAX, i32::MAX, i64::MAX) => return "infinity".to_owned(),
        (i32::MIN, i32::MIN, i64::MIN) => return "-infinity".to_owned(),
        _ => {}
    }
    fn part(out: &mut String, n: i64, unit: char) {
        if n != 0 {
            let _ = write!(out, "{n}{unit}");
        }
    }
    let mut out = String::from("P");
    part(&mut out, (months / 12).into(), 'Y');
    part(&mut out, (months % 12).into(), 'M');
    part(&mut out, days.into(), 'D');
    if micros != 0 {
        out.push('T');
        part(&mut out, micros / MICROS_PER_HOUR, 'H');
        let rest = micros % MICROS_PER_HOUR;
        part(&mut out, rest / MICROS_PER_MINUTE, 'M');
        let rest = rest % MICROS_PER_MINUTE;
        if rest != 0 {
            let sign = if rest < 0 { "-" } else { "" };
            let abs = rest.unsigned_abs();
            let _ = write!(out, "{sign}{}", abs / 1_000_000);
            let fraction = format!("{:06}", abs % 1_000_000);
            let fraction = fraction.trim_end_matches('0');
            if !fraction.is_empty() {
                let _ = write!(out, ".{fraction}");
            }
            out.push('S');
        }
    }
    out
}

/// An `interval`'s binary form: its microseconds, days and months.
fn interval_to_sql(months: i32, days: i32, micros: i64, out: &mut BytesMut) {
    out.put_i64(micros);
    out.put_i32(days);
    out.put_i32(months);
}

fn interval_from_sql(raw: &[u8]) -> Result<RowValue, Box<dyn Error + Sync + Send>> {
    let raw: [u8; 16] = raw
        .try_into()
        .map_err(|_| format!("an interval is 16 bytes, not {}", raw.len()))?;
    let micros = i64::from_be_bytes(raw[0..8].try_into().unwrap());
    let days = i32::from_be_bytes(raw[8..12].try_into().unwrap());
    let months = i32::from_be_bytes(raw[12..16].try_into().unwrap());
    Ok(RowValue::Interval {
        months,
        days,
        micros,
    })
}

/// Fails if an array of type `ty` going in binary has an element that would
/// go as text, which a binary array cannot hold: a string among other
/// values for an array of `interval`, say.
fn texts_in_binary(
    mut formats: impl Iterator<Item = Format>,
    ty: &Type,
) -> Result<(), Box<dyn Error + Sync + Send>> {
    if formats.any(|f| matches!(f, Format::Text)) {
        return Err(format!(
            "an array of type {ty} takes strings, in the server's text form, \
             or none: not strings among other values"
        )
        .into());
    }
    Ok(())
}

/// The error for a value bound to a parameter of a type [`RowValue`] has no
/// encoding of, which takes only a string.
fn not_text(kind: &str, ty: &Type) -> Box<dyn Error + Sync + Send> {
    format!(
        "{kind} not supported for column of type {ty}: pass a value of it as a string, \
         in the server's text form"
    )
    .into()
}

impl ToSql for RowValue {
    fn to_sql(&self, ty: &Type, out: &mut BytesMut) -> Result<IsNull, Box<dyn Error + Sync + Send>>
    where
        Self: Sized,
    {
        let ty = base_type(ty);
        if let Self::PVal(val) = self {
            return val.to_sql(ty, out);
        }
        if !decodes(ty) {
            return Err(not_text(self.kind(), ty));
        }
        match self {
            Self::Bytes(_) if *ty == Type::INTERVAL => {
                Err(format!("bytes not supported for column of type {ty}").into())
            }
            Self::Bytes(val) => val.to_sql(ty, out),
            Self::Uuid(val) => match *ty {
                Type::UUID => val.to_sql(ty, out),
                Type::TEXT | Type::VARCHAR => val.to_string().to_sql(ty, out),
                _ => Err(format!("uuid not supported for column of type {ty}").into()),
            },
            Self::Cidr(val) => match *ty {
                Type::CIDR => val.to_sql(ty, out),
                Type::TEXT | Type::VARCHAR => val.to_string().to_sql(ty, out),
                _ => Err(format!("cidr not supported for column of type {ty}").into()),
            },
            Self::Inet(val) => match *ty {
                Type::INET => val.to_sql(ty, out),
                Type::TEXT | Type::VARCHAR => val.to_string().to_sql(ty, out),
                _ => Err(format!("inet not supported for column of type {ty}").into()),
            },

            Self::Timestamp(val) => match *ty {
                Type::TIMESTAMP => val.to_sql(ty, out),
                // A wall-clock time without a zone is taken to be UTC.
                Type::TIMESTAMPTZ => val.and_utc().to_sql(ty, out),
                Type::TEXT | Type::VARCHAR => val.to_string().to_sql(ty, out),
                _ => Err(format!("timestamp not supported for column of type {ty}").into()),
            },
            Self::Date(val) => match *ty {
                Type::DATE => val.to_sql(ty, out),
                Type::TEXT | Type::VARCHAR => val.to_string().to_sql(ty, out),
                _ => Err(format!("date not supported for column of type {ty}").into()),
            },
            Self::Time(val) => match *ty {
                Type::TIME => val.to_sql(ty, out),
                Type::TEXT | Type::VARCHAR => val.to_string().to_sql(ty, out),
                _ => Err(format!("time not supported for column of type {ty}").into()),
            },

            Self::Interval {
                months,
                days,
                micros,
            } => match *ty {
                Type::INTERVAL => {
                    interval_to_sql(*months, *days, *micros, out);
                    Ok(IsNull::No)
                }
                _ => Err(format!("interval not supported for column of type {ty}").into()),
            },

            // `Vec`'s `to_sql` panics on a type that isn't an array.
            Self::Array(vals) => match ty.kind() {
                Kind::Array(elem) => {
                    texts_in_binary(vals.iter().map(|v| v.encode_format(elem)), ty)?;
                    vals.to_sql(ty, out)
                }
                _ => Err(format!("array not supported for column of type {ty}").into()),
            },

            Self::PVal(_) => unreachable!("handled above"),
        }
    }

    /// Any type: a string goes as text to one it has no encoding of, and
    /// anything else fails to encode, saying so.
    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, ty: &Type) -> Format {
        match self {
            Self::PVal(val) => val.encode_format(ty),
            _ => Format::Binary,
        }
    }

    to_sql_checked!();
}

impl RowValue {
    /// What the value is, for errors.
    fn kind(&self) -> &'static str {
        match self {
            Self::PVal(val) => val.kind(),
            Self::Bytes(_) => "bytes",
            Self::Uuid(_) => "uuid",
            Self::Inet(_) => "inet",
            Self::Cidr(_) => "cidr",
            Self::Timestamp(_) => "timestamp",
            Self::Date(_) => "date",
            Self::Time(_) => "time",
            Self::Array(_) => "array",
            Self::Interval { .. } => "interval",
        }
    }
}

impl PValue {
    /// What the value is, for errors.
    fn kind(&self) -> &'static str {
        match self {
            PValue::Null => "null",
            PValue::Bool(_) => "bool",
            PValue::Number(_) => "number",
            PValue::Decimal(_) => "decimal",
            PValue::String(_) => "string",
            PValue::DateTime(_) => "datetime",
            PValue::Array(_) => "array",
            PValue::Object(_) => "object",
        }
    }
}

impl ToSql for PValue {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn Error + Sync + Send>> {
        let ty = base_type(ty);
        // What `encode_format` sends as text.
        match self {
            PValue::String(str) if string_as_text(ty) => {
                out.put_slice(str.as_bytes());
                return Ok(IsNull::No);
            }
            PValue::Array(items) if array_as_text(ty, items) => {
                let Kind::Array(elem) = ty.kind() else {
                    unreachable!("an array type")
                };
                write_array_text(items, array_delimiter(elem), out);
                return Ok(IsNull::No);
            }
            PValue::Null if !decodes(ty) => return Ok(IsNull::Yes),
            _ if !decodes(ty) => return Err(not_text(self.kind(), ty)),
            _ => {}
        }
        match *ty {
            Type::JSON | Type::JSONB => {
                if *ty == Type::JSONB {
                    out.put_u8(1);
                }

                let mut ser = serde_json::ser::Serializer::new(out.writer());
                self.serialize(&mut ser)?;
                Ok(IsNull::No)
            }

            _ => match self {
                PValue::Null => Ok(IsNull::Yes),
                PValue::Bool(bool) => match *ty {
                    Type::BOOL => bool.to_sql(ty, out),
                    Type::TEXT | Type::VARCHAR => bool.to_string().to_sql(ty, out),
                    _ => Err(format!("bool not supported for column of type {ty}").into()),
                },

                PValue::String(str) => match *ty {
                    Type::TEXT | Type::VARCHAR | Type::NAME | Type::BPCHAR => str.to_sql(ty, out),
                    Type::BYTEA => {
                        let val = str.as_bytes();
                        val.to_sql(ty, out)
                    }
                    Type::TIMESTAMP => {
                        let val = str.parse::<chrono::NaiveDateTime>().map_err(Box::new)?;
                        val.to_sql(ty, out)
                    }
                    Type::TIMESTAMPTZ => {
                        let val = chrono::DateTime::parse_from_rfc3339(str).map_err(Box::new)?;
                        val.with_timezone(&chrono::Utc).to_sql(ty, out)
                    }
                    Type::DATE => {
                        let val =
                            chrono::NaiveDate::parse_from_str(str, "%Y-%m-%d").map_err(Box::new)?;
                        val.to_sql(ty, out)
                    }
                    Type::TIME => {
                        let val =
                            chrono::NaiveTime::parse_from_str(str, "%H:%M:%S").map_err(Box::new)?;
                        val.to_sql(ty, out)
                    }
                    Type::UUID => {
                        let val = Uuid::parse_str(str).context("unable to parse uuid")?;
                        val.to_sql(ty, out)
                    }
                    Type::CIDR => {
                        let val = cidr::IpCidr::from_str(str).context("unable to parse cidr")?;
                        val.to_sql(ty, out)
                    }
                    Type::INET => {
                        let val = cidr::IpInet::from_str(str).context("unable to parse inet")?;
                        val.to_sql(ty, out)
                    }
                    Type::NUMERIC => {
                        let d = Decimal::from_str(str)?;
                        d.to_sql(ty, out)
                    }
                    _ => {
                        if matches!(ty.kind(), Kind::Enum(_)) || is_citext(ty) {
                            str.to_sql(ty, out)
                        } else if is_pgvector(ty) {
                            let val: pgvector::Vector =
                                serde_json::from_str(str).context("unable to parse vector")?;
                            val.to_sql(ty, out)
                        } else {
                            Err(format!("string not supported for column of type {ty}").into())
                        }
                    }
                },

                PValue::Number(num) => match *ty {
                    Type::INT2 => {
                        let val: Result<i16, _> = if num.is_i64() {
                            num.as_i64().unwrap().try_into()
                        } else if num.is_u64() {
                            num.as_u64().unwrap().try_into()
                        } else if num.is_f64() {
                            let float = num.as_f64().unwrap();
                            let res = float as i16;
                            if res as f64 == float {
                                Ok(res)
                            } else {
                                return Err(format!("number {float} is not an i16").into());
                            }
                        } else {
                            return Err(format!("unsupported number: {num:?}").into());
                        };
                        val.map_err(Box::new)?.to_sql(ty, out)
                    }
                    Type::INT4 => {
                        let val: Result<i32, _> = if num.is_i64() {
                            num.as_i64().unwrap().try_into()
                        } else if num.is_u64() {
                            num.as_u64().unwrap().try_into()
                        } else if num.is_f64() {
                            let float = num.as_f64().unwrap();
                            let res = float as i32;
                            if res as f64 == float {
                                Ok(res)
                            } else {
                                return Err(format!("number {float} is not an i32").into());
                            }
                        } else {
                            return Err(format!("unsupported number: {num:?}").into());
                        };
                        val.map_err(Box::new)?.to_sql(ty, out)
                    }
                    Type::INT8 => {
                        let val: Result<i64, _> = if num.is_i64() {
                            Ok(num.as_i64().unwrap())
                        } else if num.is_u64() {
                            num.as_u64().unwrap().try_into()
                        } else if num.is_f64() {
                            let float = num.as_f64().unwrap();
                            let res = float as i64;
                            if res as f64 == float {
                                Ok(res)
                            } else {
                                return Err(format!("number {float} is not an i64").into());
                            }
                        } else {
                            return Err(format!("unsupported number: {num:?}").into());
                        };
                        val.map_err(Box::new)?.to_sql(ty, out)
                    }
                    Type::FLOAT4 => {
                        let val: f32 = if num.is_i64() {
                            num.as_i64().unwrap() as f32
                        } else if num.is_u64() {
                            num.as_u64().unwrap() as f32
                        } else if num.is_f64() {
                            num.as_f64().unwrap() as f32
                        } else {
                            return Err(format!("unsupported number: {num:?}").into());
                        };
                        val.to_sql(ty, out)
                    }
                    Type::FLOAT8 => {
                        let val: f64 = if num.is_i64() {
                            num.as_i64().unwrap() as f64
                        } else if num.is_u64() {
                            num.as_u64().unwrap() as f64
                        } else if num.is_f64() {
                            num.as_f64().unwrap()
                        } else {
                            return Err(format!("unsupported number: {num:?}").into());
                        };
                        val.to_sql(ty, out)
                    }
                    Type::OID => {
                        let val: Result<u32, _> = if num.is_i64() {
                            num.as_i64().unwrap().try_into()
                        } else if num.is_u64() {
                            num.as_u64().unwrap().try_into()
                        } else if num.is_f64() {
                            let float = num.as_f64().unwrap();
                            let res = float as u32;
                            if res as f64 == float {
                                Ok(res)
                            } else {
                                return Err(format!("number {float} is not an u32").into());
                            }
                        } else {
                            return Err(format!("unsupported number: {num:?}").into());
                        };
                        val.map_err(Box::new)?.to_sql(ty, out)
                    }
                    Type::NUMERIC => {
                        let num_str = num.to_string();
                        let d = Decimal::from_str(&num_str)?;
                        d.to_sql(ty, out)
                    }
                    Type::TEXT | Type::VARCHAR => self.to_string().to_sql(ty, out),
                    Type::INTERVAL | Type::BPCHAR => {
                        Err(format!("number not supported for column of type {ty}").into())
                    }
                    _ if is_citext(ty) => {
                        Err(format!("number not supported for column of type {ty}").into())
                    }
                    _ => {
                        if num.is_i64() {
                            num.as_i64().unwrap().to_sql(ty, out)
                        } else if num.is_u64() {
                            (num.as_u64().unwrap() as i64).to_sql(ty, out)
                        } else if num.is_f64() {
                            num.as_f64().unwrap().to_sql(ty, out)
                        } else {
                            Err(format!("unsupported number: {num:?}").into())
                        }
                    }
                },
                PValue::Decimal(d) => match *ty {
                    Type::NUMERIC => d.to_sql(ty, out),
                    Type::FLOAT4 => {
                        let val =
                            f32::try_from(d).map_err(|_| "Cannot convert decimal to FLOAT4")?;
                        val.to_sql(ty, out)
                    }
                    Type::FLOAT8 => {
                        let val =
                            f64::try_from(d).map_err(|_| "Cannot convert decimal to FLOAT8")?;
                        val.to_sql(ty, out)
                    }
                    Type::INT2 => {
                        let val = i16::try_from(d).map_err(|_| "Cannot convert decimal to INT2")?;
                        val.to_sql(ty, out)
                    }
                    Type::INT4 => {
                        let val = i32::try_from(d).map_err(|_| "Cannot convert decimal to INT4")?;
                        val.to_sql(ty, out)
                    }
                    Type::INT8 => {
                        let val = i64::try_from(d).map_err(|_| "Cannot convert decimal to INT8")?;
                        val.to_sql(ty, out)
                    }
                    Type::TEXT | Type::VARCHAR => {
                        let decimal_str = d.to_string();
                        decimal_str.to_sql(ty, out)
                    }

                    _ => Err(format!("unsupported type for Decimal: {ty}").into()),
                },
                PValue::DateTime(dt) => match *ty {
                    Type::DATE => dt.naive_utc().date().to_sql(ty, out),
                    Type::TIMESTAMP => dt.naive_utc().to_sql(ty, out),
                    Type::TIMESTAMPTZ => dt.to_sql(ty, out),
                    Type::TEXT | Type::VARCHAR => dt.to_rfc3339().to_sql(ty, out),
                    _ => Err(format!("unsupported type for DateTime: {ty}").into()),
                },
                PValue::Array(arr) => {
                    if is_pgvector(ty) {
                        let floats = arr
                            .iter()
                            .map(|v| match v {
                                PValue::Number(n) => n
                                    .as_f64()
                                    .or_else(|| n.as_i64().map(|i| i as f64))
                                    .or_else(|| n.as_u64().map(|u| u as f64))
                                    .map(|f| f as f32)
                                    .ok_or_else(|| "vector element must be a number".into()),
                                _ => Err("vector element must be a number".into()),
                            })
                            .collect::<Result<Vec<f32>, Box<dyn Error + Sync + Send>>>()?;
                        pgvector::Vector::from(floats).to_sql(ty, out)
                    } else if let Kind::Array(elem) = ty.kind() {
                        texts_in_binary(arr.iter().map(|v| v.encode_format(elem)), ty)?;
                        arr.to_sql(ty, out)
                    } else {
                        // `Vec`'s `to_sql` panics on a type that isn't an array.
                        Err(format!("array not supported for column of type {ty}").into())
                    }
                }
                PValue::Object(_) => {
                    Err(format!("object not supported for column of type {ty}").into())
                }
            },
        }
    }

    /// Any type, as [`RowValue`]'s `accepts`.
    fn accepts(_: &Type) -> bool {
        true
    }

    /// Text for a string a type has no encoding of (see `to_sql`), binary
    /// for anything else.
    fn encode_format(&self, ty: &Type) -> Format {
        let ty = base_type(ty);
        match self {
            PValue::String(_) if string_as_text(ty) => Format::Text,
            PValue::Array(items) if array_as_text(ty, items) => Format::Text,
            _ => Format::Binary,
        }
    }

    to_sql_checked!();
}

impl<'a> FromSql<'a> for RowValue {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(match *ty {
            Type::BYTEA => {
                let val: Vec<u8> = FromSql::from_sql(ty, raw)?;
                Self::Bytes(val)
            }
            Type::UUID => {
                let val: uuid::Uuid = FromSql::from_sql(ty, raw)?;
                Self::Uuid(val)
            }
            Type::CIDR => {
                let val: cidr::IpCidr = FromSql::from_sql(ty, raw)?;
                Self::Cidr(val)
            }
            Type::INET => {
                let val: cidr::IpInet = FromSql::from_sql(ty, raw)?;
                Self::Inet(val)
            }
            Type::TIMESTAMP => Self::Timestamp(FromSql::from_sql(ty, raw)?),
            Type::DATE => Self::Date(FromSql::from_sql(ty, raw)?),
            Type::TIME => Self::Time(FromSql::from_sql(ty, raw)?),
            Type::INTERVAL => interval_from_sql(raw)?,
            // A domain's column comes with its base type, but the elements of
            // an array of a domain are the domain's.
            _ if matches!(ty.kind(), Kind::Domain(_)) => Self::from_sql(base_type(ty), raw)?,
            // Arrays decode element-wise as `RowValue`, before falling back to
            // `PValue`. `accepts` admits an array whose *element* type this type
            // handles, so deferring to `PValue` here rejected `bytea[]` and
            // `uuid[]` outright, and silently downgraded `cidr[]`/`inet[]` to
            // arrays of strings.
            _ if matches!(ty.kind(), Kind::Array(_)) && !is_pgvector(ty) => {
                let vals: Vec<RowValue> = FromSql::from_sql(ty, raw)?;
                Self::Array(vals)
            }
            _ => {
                if <PValue as FromSql>::accepts(ty) {
                    Self::PVal(FromSql::from_sql(ty, raw)?)
                } else {
                    return Err(format!("unsupported type: {ty:?}").into());
                }
            }
        })
    }

    fn from_sql_null(_: &Type) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(Self::PVal(PValue::Null))
    }

    fn accepts(ty: &Type) -> bool {
        matches!(
            *ty,
            Type::BYTEA
                | Type::UUID
                | Type::CIDR
                | Type::INET
                | Type::TIMESTAMP
                | Type::DATE
                | Type::TIME
                | Type::INTERVAL
        ) || matches!(ty.kind(), Kind::Array(ty) if <RowValue as FromSql>::accepts(ty))
            || matches!(ty.kind(), Kind::Domain(ty) if <RowValue as FromSql>::accepts(ty))
            || <PValue as FromSql>::accepts(ty)
    }
}

impl<'a> FromSql<'a> for PValue {
    fn from_sql(ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(match *ty {
            Type::BOOL => {
                let val: bool = FromSql::from_sql(ty, raw)?;
                PValue::Bool(val)
            }
            Type::TEXT | Type::VARCHAR | Type::NAME | Type::BPCHAR => {
                let val: String = FromSql::from_sql(ty, raw)?;
                PValue::String(val)
            }
            Type::INT2 => {
                let val: i16 = FromSql::from_sql(ty, raw)?;
                PValue::Number(serde_json::Number::from(val))
            }
            Type::INT4 => {
                let val: i32 = FromSql::from_sql(ty, raw)?;
                PValue::Number(serde_json::Number::from(val))
            }
            Type::INT8 => {
                let val: i64 = FromSql::from_sql(ty, raw)?;
                PValue::Number(serde_json::Number::from(val))
            }
            Type::OID => {
                let val: u32 = FromSql::from_sql(ty, raw)?;
                PValue::Number(serde_json::Number::from(val))
            }
            Type::JSON | Type::JSONB => {
                let val: serde_json::Value = FromSql::from_sql(ty, raw)?;
                val.into()
            }
            Type::FLOAT4 => {
                let val: f32 = FromSql::from_sql(ty, raw)?;
                match serde_json::Number::from_f64(val as f64) {
                    Some(num) => PValue::Number(num),
                    None => PValue::Null,
                }
            }
            Type::FLOAT8 => {
                let val: f64 = FromSql::from_sql(ty, raw)?;
                match serde_json::Number::from_f64(val) {
                    Some(num) => PValue::Number(num),
                    None => PValue::Null,
                }
            }
            Type::NUMERIC => {
                let d = Decimal::from_sql(ty, raw)?;
                PValue::Decimal(d)
            }
            Type::TIMESTAMP => {
                let val: DateTime = FromSql::from_sql(ty, raw)?;
                PValue::DateTime(val)
            }
            Type::TIMESTAMPTZ => {
                let val: DateTime = FromSql::from_sql(ty, raw)?;
                PValue::DateTime(val)
            }
            Type::DATE => {
                let val: chrono::NaiveDate = FromSql::from_sql(ty, raw)?;
                PValue::String(val.to_string())
            }
            Type::TIME => {
                let val: chrono::NaiveTime = FromSql::from_sql(ty, raw)?;
                PValue::String(val.to_string())
            }
            Type::CIDR => {
                let val: cidr::IpCidr = FromSql::from_sql(ty, raw)?;
                PValue::String(val.to_string())
            }
            Type::INET => {
                let val: cidr::IpInet = FromSql::from_sql(ty, raw)?;
                PValue::String(val.to_string())
            }

            _ => {
                if let Kind::Array(_) = ty.kind() {
                    let val: Vec<_> = FromSql::from_sql(ty, raw)?;
                    PValue::Array(val)
                } else if matches!(ty.kind(), Kind::Enum(_)) || is_citext(ty) {
                    let val = std::str::from_utf8(raw)?;
                    PValue::String(val.to_string())
                } else if is_pgvector(ty) {
                    let val: pgvector::Vector = FromSql::from_sql(ty, raw)?;
                    let arr = val
                        .as_slice()
                        .iter()
                        .map(|n| match serde_json::Number::from_f64(*n as f64) {
                            Some(num) => PValue::Number(num),
                            None => PValue::Null,
                        })
                        .collect();
                    PValue::Array(arr)
                } else {
                    return Err(format!("unsupported type: {ty:?}").into());
                }
            }
        })
    }

    fn from_sql_null(_: &Type) -> Result<Self, Box<dyn Error + Sync + Send>> {
        Ok(PValue::Null)
    }

    fn accepts(ty: &Type) -> bool {
        matches!(
            *ty,
            Type::BOOL
                | Type::TEXT
                | Type::VARCHAR
                | Type::INT2
                | Type::INT4
                | Type::INT8
                | Type::OID
                | Type::JSONB
                | Type::JSON
                | Type::FLOAT4
                | Type::FLOAT8
                | Type::TIMESTAMP
                | Type::TIMESTAMPTZ
                | Type::DATE
                | Type::TIME
                | Type::CIDR
                | Type::INET
                | Type::NAME
                | Type::BPCHAR
                | Type::NUMERIC
        ) || matches!(ty.kind(), Kind::Enum(_))
            || matches!(ty.kind(), Kind::Array(ty) if <PValue as FromSql>::accepts(ty))
            || is_pgvector(ty)
            || is_citext(ty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use serde_json::json;
    use tokio_postgres::types::Type;

    #[test]
    fn test_rowvalue_to_sql_bytes() {
        let value = RowValue::Bytes(vec![1, 2, 3]);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&Type::BYTEA, &mut buf);
        assert!(result.is_ok());
        assert_eq!(buf, vec![1, 2, 3]);
    }

    #[test]
    fn test_rowvalue_to_sql_uuid() {
        let uuid = Uuid::nil();
        let value = RowValue::Uuid(uuid);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&Type::UUID, &mut buf);
        assert!(result.is_ok());
    }

    #[test]
    fn test_rowvalue_to_sql_pval() {
        let value = RowValue::PVal(PValue::String("test".to_string()));
        let mut buf = BytesMut::new();
        let result = value.to_sql(&Type::TEXT, &mut buf);
        assert!(result.is_ok());
    }

    #[test]
    fn test_pvalue_to_sql_json() {
        let value: PValue = json!({"key": "value"}).into();
        let mut buf = BytesMut::new();
        let result = value.to_sql(&Type::JSONB, &mut buf);
        assert!(result.is_ok());
        assert_eq!(buf[0], 1); // JSONB prefix
    }

    #[test]
    fn test_pvalue_to_sql_number() {
        let value = PValue::Number(serde_json::Number::from(42));
        let mut buf = BytesMut::new();
        let result = value.to_sql(&Type::INT4, &mut buf);
        assert!(result.is_ok());
    }

    #[test]
    fn test_rowvalue_from_sql_bytes() {
        let raw = &[1, 2, 3];
        let result = RowValue::from_sql(&Type::BYTEA, raw);
        assert!(result.is_ok());
        if let RowValue::Bytes(val) = result.unwrap() {
            assert_eq!(val, vec![1, 2, 3]);
        } else {
            panic!("Expected RowValue::Bytes");
        }
    }

    #[test]
    fn test_rowvalue_from_sql_uuid() {
        let uuid = Uuid::nil();
        let raw = uuid.as_bytes();
        let result = RowValue::from_sql(&Type::UUID, raw);
        assert!(result.is_ok());
        if let RowValue::Uuid(val) = result.unwrap() {
            assert_eq!(val, uuid);
        } else {
            panic!("Expected RowValue::Uuid");
        }
    }

    #[test]
    fn test_rowvalue_to_sql_cidr() {
        let cidr = cidr::IpCidr::new(std::net::Ipv4Addr::new(192, 168, 0, 0).into(), 16).unwrap();
        let value = RowValue::Cidr(cidr);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&Type::CIDR, &mut buf);
        assert!(result.is_ok());
    }

    #[test]
    fn test_rowvalue_from_sql_cidr() {
        let cidr = cidr::IpCidr::new(std::net::Ipv4Addr::new(192, 168, 0, 0).into(), 16).unwrap();
        let mut buf = BytesMut::new();
        cidr.to_sql(&Type::CIDR, &mut buf).unwrap();
        let result = RowValue::from_sql(&Type::CIDR, &buf);
        assert!(result.is_ok());
        if let RowValue::Cidr(val) = result.unwrap() {
            assert_eq!(val, cidr);
        } else {
            panic!("Expected RowValue::Cidr");
        }
    }

    #[test]
    fn test_rowvalue_to_sql_inet() {
        let inet = cidr::IpInet::new_host(std::net::Ipv4Addr::new(192, 168, 1, 1).into());
        let value = RowValue::Inet(inet);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&Type::INET, &mut buf);
        assert!(result.is_ok());
    }

    #[test]
    fn test_rowvalue_from_sql_inet() {
        let inet = cidr::IpInet::new_host(std::net::Ipv4Addr::new(192, 168, 1, 1).into());
        let mut buf = BytesMut::new();
        inet.to_sql(&Type::INET, &mut buf).unwrap();
        let result = RowValue::from_sql(&Type::INET, &buf);
        assert!(result.is_ok());
        if let RowValue::Inet(val) = result.unwrap() {
            assert_eq!(val, inet);
        } else {
            panic!("Expected RowValue::Inet");
        }
    }

    #[test]
    fn test_pvalue_from_sql_bool() {
        let raw = &[1]; // true
        let result = PValue::from_sql(&Type::BOOL, raw);
        assert!(result.is_ok());
        if let PValue::Bool(val) = result.unwrap() {
            assert!(val);
        } else {
            panic!("Expected PValue::Bool");
        }
    }

    #[test]
    fn test_pvalue_from_sql_string() {
        let raw = b"test";
        let result = PValue::from_sql(&Type::TEXT, raw);
        assert!(result.is_ok());
        if let PValue::String(val) = result.unwrap() {
            assert_eq!(val, "test");
        } else {
            panic!("Expected PValue::String");
        }
    }

    #[test]
    fn test_pvalue_from_sql_name() {
        let raw = b"test";
        let result = PValue::from_sql(&Type::NAME, raw);
        assert!(result.is_ok());
        if let PValue::String(val) = result.unwrap() {
            assert_eq!(val, "test");
        } else {
            panic!("Expected PValue::String");
        }
    }

    #[test]
    fn test_pvalue_from_sql_number() {
        let raw = &[0, 0, 0, 42]; // INT4 representation of 42
        let result = PValue::from_sql(&Type::INT4, raw);
        assert!(result.is_ok());
        if let PValue::Number(val) = result.unwrap() {
            assert_eq!(val.as_i64().unwrap(), 42);
        } else {
            panic!("Expected PValue::Number");
        }
    }

    #[test]
    fn test_pvalue_to_sql_invalid_type() {
        let value = PValue::String("test".to_string());
        let mut buf = BytesMut::new();
        let result = value.to_sql(&Type::BOOL, &mut buf); // Invalid type
        assert!(result.is_err());
    }

    #[test]
    fn test_rowvalue_from_sql_invalid_type() {
        let raw = &[1, 2, 3];
        let result = RowValue::from_sql(&Type::BOOL, raw); // Invalid type
        assert!(result.is_err());
    }

    #[test]
    fn test_pvalue_from_sql_null() {
        let result = PValue::from_sql_null(&Type::TEXT);
        assert!(result.is_ok());
        if let PValue::Null = result.unwrap() {
            // Expected null value
        } else {
            panic!("Expected PValue::Null");
        }
    }

    #[test]
    fn test_rowvalue_from_sql_null() {
        let result = RowValue::from_sql_null(&Type::TEXT);
        assert!(result.is_ok());
        if let RowValue::PVal(PValue::Null) = result.unwrap() {
            // Expected null value
        } else {
            panic!("Expected RowValue::PVal(PValue::Null)");
        }
    }

    #[test]
    fn test_pvalue_to_sql_array() {
        let value = PValue::Array(vec![
            PValue::Number(serde_json::Number::from(1)),
            PValue::Number(serde_json::Number::from(2)),
        ]);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&Type::INT4_ARRAY, &mut buf);
        assert!(result.is_ok());
    }

    #[test]
    fn test_pvalue_from_sql_array() {
        // raw representation of INT4_ARRAY with values 1,2,3
        let raw: &[u8] = &[
            0, 0, 0, 1, // dimentions
            0, 0, 0, 0, // has nulls
            0, 0, 0, 23, // element type
            0, 0, 0, 3, // array length
            0, 0, 0, 1, // lower bound
            0, 0, 0, 4, // value length
            0, 0, 0, 1, // value
            0, 0, 0, 4, // value length
            0, 0, 0, 2, // value
            0, 0, 0, 4, // value length
            0, 0, 0, 3, // value
        ];

        let result = PValue::from_sql(&Type::INT4_ARRAY, raw);
        assert!(result.is_ok());
        if let PValue::Array(val) = result.unwrap() {
            assert_eq!(val.len(), 3);
            assert_eq!(
                val,
                vec![
                    PValue::Number(1.into()),
                    PValue::Number(2.into()),
                    PValue::Number(3.into())
                ]
            );
        } else {
            panic!("Expected PValue::Array");
        }
    }

    #[test]
    fn test_pvalue_to_sql_pgvector_from_string() {
        // Create a mock vector type
        let vector_type = Type::new("vector".to_string(), 0, Kind::Simple, "".to_string());

        // Test valid vector string
        let value = PValue::String("[1.0, 2.0, 3.0]".to_string());
        let mut buf = BytesMut::new();
        let result = value.to_sql(&vector_type, &mut buf);
        assert!(result.is_ok());

        // Test invalid vector string
        let value = PValue::String("invalid".to_string());
        let mut buf = BytesMut::new();
        let result = value.to_sql(&vector_type, &mut buf);
        assert!(result.is_err());
    }

    #[test]
    fn test_pvalue_to_sql_pgvector_from_array() {
        // Create a mock vector type
        let vector_type = Type::new("vector".to_string(), 0, Kind::Simple, "".to_string());

        // Test valid array of numbers
        let value = PValue::Array(vec![
            PValue::Number(serde_json::Number::from_f64(1.0).unwrap()),
            PValue::Number(serde_json::Number::from_f64(2.5).unwrap()),
            PValue::Number(serde_json::Number::from_f64(3.75).unwrap()),
        ]);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&vector_type, &mut buf);
        assert!(result.is_ok());

        // Test array with integer numbers (should convert to f32)
        let value = PValue::Array(vec![
            PValue::Number(serde_json::Number::from(1)),
            PValue::Number(serde_json::Number::from(2)),
            PValue::Number(serde_json::Number::from(3)),
        ]);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&vector_type, &mut buf);
        assert!(result.is_ok());

        // Test array with non-number elements
        let value = PValue::Array(vec![
            PValue::Number(serde_json::Number::from(1)),
            PValue::String("not a number".to_string()),
        ]);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&vector_type, &mut buf);
        assert!(result.is_err());

        // Test array with null
        let value = PValue::Array(vec![
            PValue::Number(serde_json::Number::from(1)),
            PValue::Null,
        ]);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&vector_type, &mut buf);
        assert!(result.is_err());
    }

    #[test]
    fn test_pvalue_from_sql_pgvector() {
        // Create a mock vector type
        let vector_type = Type::new("vector".to_string(), 0, Kind::Simple, "".to_string());

        // Create a pgvector and serialize it
        let vector = pgvector::Vector::from(vec![1.0f32, 2.5f32, 3.75f32]);
        let mut buf = BytesMut::new();
        vector.to_sql(&vector_type, &mut buf).unwrap();

        // Test deserialization
        let result = PValue::from_sql(&vector_type, &buf);
        assert!(result.is_ok());

        if let PValue::Array(arr) = result.unwrap() {
            assert_eq!(arr.len(), 3);

            // Check values (allowing for float precision)
            if let PValue::Number(n) = &arr[0] {
                assert_eq!(n.as_f64().unwrap(), 1.0);
            } else {
                panic!("Expected PValue::Number");
            }

            if let PValue::Number(n) = &arr[1] {
                assert_eq!(n.as_f64().unwrap(), 2.5);
            } else {
                panic!("Expected PValue::Number");
            }

            if let PValue::Number(n) = &arr[2] {
                assert_eq!(n.as_f64().unwrap(), 3.75);
            } else {
                panic!("Expected PValue::Number");
            }
        } else {
            panic!("Expected PValue::Array");
        }
    }

    #[test]
    fn test_pgvector_roundtrip() {
        // Create a mock vector type
        let vector_type = Type::new("vector".to_string(), 0, Kind::Simple, "".to_string());

        // Test roundtrip with array input
        let original = PValue::Array(vec![
            PValue::Number(serde_json::Number::from_f64(1.1).unwrap()),
            PValue::Number(serde_json::Number::from_f64(2.2).unwrap()),
            PValue::Number(serde_json::Number::from_f64(3.3).unwrap()),
        ]);

        // Serialize
        let mut buf = BytesMut::new();
        original.to_sql(&vector_type, &mut buf).unwrap();

        // Deserialize
        let deserialized = PValue::from_sql(&vector_type, &buf).unwrap();

        // Verify
        if let PValue::Array(arr) = deserialized {
            assert_eq!(arr.len(), 3);
            if let (PValue::Number(n1), PValue::Number(n2), PValue::Number(n3)) =
                (&arr[0], &arr[1], &arr[2])
            {
                assert!((n1.as_f64().unwrap() - 1.1).abs() < 0.01);
                assert!((n2.as_f64().unwrap() - 2.2).abs() < 0.01);
                assert!((n3.as_f64().unwrap() - 3.3).abs() < 0.01);
            } else {
                panic!("Expected all elements to be numbers");
            }
        } else {
            panic!("Expected PValue::Array");
        }
    }

    #[test]
    fn test_pgvector_edge_cases() {
        // Create a mock vector type
        let vector_type = Type::new("vector".to_string(), 0, Kind::Simple, "".to_string());

        // Test empty vector
        let value = PValue::Array(vec![]);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&vector_type, &mut buf);
        assert!(result.is_ok());

        // Test single element vector
        let value = PValue::Array(vec![PValue::Number(
            serde_json::Number::from_f64(42.0).unwrap(),
        )]);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&vector_type, &mut buf);
        assert!(result.is_ok());

        // Test with special float values
        let value = PValue::Array(vec![
            PValue::Number(serde_json::Number::from_f64(0.0).unwrap()),
            PValue::Number(serde_json::Number::from_f64(-1.0).unwrap()),
            PValue::Number(serde_json::Number::from_f64(f64::MAX).unwrap()),
        ]);
        let mut buf = BytesMut::new();
        let result = value.to_sql(&vector_type, &mut buf);
        assert!(result.is_ok());
    }

    #[test]
    fn test_pgvector_nan_infinity_handling() {
        // Create a mock vector type
        let vector_type = Type::new("vector".to_string(), 0, Kind::Simple, "".to_string());

        // Test that NaN values result in PValue::Null when deserializing
        let vector = pgvector::Vector::from(vec![1.0f32, f32::NAN, 3.0f32]);
        let mut buf = BytesMut::new();
        vector.to_sql(&vector_type, &mut buf).unwrap();

        let result = PValue::from_sql(&vector_type, &buf).unwrap();
        if let PValue::Array(arr) = result {
            assert_eq!(arr.len(), 3);
            assert!(matches!(&arr[0], PValue::Number(_)));
            assert!(matches!(&arr[1], PValue::Null)); // NaN becomes Null
            assert!(matches!(&arr[2], PValue::Number(_)));
        } else {
            panic!("Expected PValue::Array");
        }

        // Test positive infinity
        let vector = pgvector::Vector::from(vec![f32::INFINITY]);
        let mut buf = BytesMut::new();
        vector.to_sql(&vector_type, &mut buf).unwrap();

        let result = PValue::from_sql(&vector_type, &buf).unwrap();
        if let PValue::Array(arr) = result {
            assert_eq!(arr.len(), 1);
            assert!(matches!(&arr[0], PValue::Null)); // Infinity becomes Null
        } else {
            panic!("Expected PValue::Array");
        }

        // Test negative infinity
        let vector = pgvector::Vector::from(vec![f32::NEG_INFINITY]);
        let mut buf = BytesMut::new();
        vector.to_sql(&vector_type, &mut buf).unwrap();

        let result = PValue::from_sql(&vector_type, &buf).unwrap();
        if let PValue::Array(arr) = result {
            assert_eq!(arr.len(), 1);
            assert!(matches!(&arr[0], PValue::Null)); // Negative infinity becomes Null
        } else {
            panic!("Expected PValue::Array");
        }
    }

    #[test]
    fn test_rowvalue_from_sql_keeps_numeric_scale() {
        let mut buf = BytesMut::new();
        Decimal::from_str("7.00")
            .unwrap()
            .to_sql(&Type::NUMERIC, &mut buf)
            .unwrap();
        match RowValue::from_sql(&Type::NUMERIC, &buf).unwrap() {
            RowValue::PVal(PValue::Decimal(d)) => assert_eq!(d.to_string(), "7.00"),
            other => panic!("expected a decimal, got {other:?}"),
        }
    }

    #[test]
    fn test_rowvalue_dates_and_times_keep_their_types() {
        let ts = chrono::NaiveDate::from_ymd_opt(2026, 10, 25)
            .unwrap()
            .and_hms_micro_opt(18, 30, 1, 250)
            .unwrap();
        let mut buf = BytesMut::new();
        ts.to_sql(&Type::TIMESTAMP, &mut buf).unwrap();
        assert!(matches!(
            RowValue::from_sql(&Type::TIMESTAMP, &buf).unwrap(),
            RowValue::Timestamp(v) if v == ts
        ));
        // The same bytes as a timestamptz are a point in time.
        assert!(matches!(
            RowValue::from_sql(&Type::TIMESTAMPTZ, &buf).unwrap(),
            RowValue::PVal(PValue::DateTime(v)) if v == ts.and_utc()
        ));

        let mut buf = BytesMut::new();
        ts.date().to_sql(&Type::DATE, &mut buf).unwrap();
        assert!(matches!(
            RowValue::from_sql(&Type::DATE, &buf).unwrap(),
            RowValue::Date(v) if v == ts.date()
        ));

        let mut buf = BytesMut::new();
        ts.time().to_sql(&Type::TIME, &mut buf).unwrap();
        assert!(matches!(
            RowValue::from_sql(&Type::TIME, &buf).unwrap(),
            RowValue::Time(v) if v == ts.time()
        ));
    }

    #[test]
    fn test_rowvalue_timestamp_to_sql() {
        let ts = chrono::NaiveDate::from_ymd_opt(2026, 10, 25)
            .unwrap()
            .and_hms_opt(18, 30, 0)
            .unwrap();
        let value = RowValue::Timestamp(ts);
        for ty in [Type::TIMESTAMP, Type::TIMESTAMPTZ] {
            let mut buf = BytesMut::new();
            value.to_sql_checked(&ty, &mut buf).unwrap();
            let mut want = BytesMut::new();
            ts.to_sql(&Type::TIMESTAMP, &mut want).unwrap();
            assert_eq!(buf, want, "a naive timestamp is UTC in a {ty} column");
        }
        assert!(
            value
                .to_sql_checked(&Type::DATE, &mut BytesMut::new())
                .is_err()
        );
    }

    /// A type the core knows nothing of, as one an extension adds.
    fn extension_type(name: &str) -> Type {
        Type::new(name.to_string(), 90_001, Kind::Simple, "public".to_string())
    }

    fn domain(base: Type) -> Type {
        Type::new(
            "mydomain".to_string(),
            90_002,
            Kind::Domain(base),
            "public".to_string(),
        )
    }

    fn array_of(elem: Type) -> Type {
        Type::new(
            format!("_{}", elem.name()),
            90_003,
            Kind::Array(elem),
            "public".to_string(),
        )
    }

    /// Encodes `value` for a parameter of type `ty` as `encode_bind` does:
    /// its format, and its bytes or the error.
    fn encode(value: &RowValue, ty: &Type) -> (&'static str, Result<Option<Vec<u8>>, String>) {
        let format = match value.encode_format(ty) {
            Format::Text => "text",
            Format::Binary => "binary",
        };
        let mut buf = BytesMut::new();
        let result = match value.to_sql_checked(ty, &mut buf) {
            Ok(IsNull::No) => Ok(Some(buf.to_vec())),
            Ok(IsNull::Yes) => Ok(None),
            Err(e) => Err(e.to_string()),
        };
        (format, result)
    }

    fn string(s: &str) -> RowValue {
        RowValue::PVal(PValue::String(s.to_string()))
    }

    #[test]
    fn interval_round_trips_in_binary() {
        let value = RowValue::Interval {
            months: 14,
            days: -3,
            micros: 4 * 3_600_000_000 + 5,
        };
        let (format, bytes) = encode(&value, &Type::INTERVAL);
        assert_eq!(format, "binary");
        let bytes = bytes.unwrap().unwrap();
        let mut want = Vec::new();
        want.extend_from_slice(&(4i64 * 3_600_000_000 + 5).to_be_bytes());
        want.extend_from_slice(&(-3i32).to_be_bytes());
        want.extend_from_slice(&14i32.to_be_bytes());
        assert_eq!(bytes, want, "microseconds, days, months");
        assert!(matches!(
            RowValue::from_sql(&Type::INTERVAL, &bytes).unwrap(),
            RowValue::Interval { months: 14, days: -3, micros } if micros == 4 * 3_600_000_000 + 5
        ));
        // A domain over interval is one.
        assert!(matches!(
            RowValue::from_sql(&domain(Type::INTERVAL), &bytes).unwrap(),
            RowValue::Interval { months: 14, .. }
        ));
        assert!(RowValue::from_sql(&Type::INTERVAL, &bytes[..15]).is_err());
    }

    #[test]
    fn an_interval_goes_only_to_an_interval() {
        let value = RowValue::Interval {
            months: 1,
            days: 0,
            micros: 0,
        };
        for ty in [Type::TEXT, Type::INT8, Type::TIMESTAMP] {
            let (_, result) = encode(&value, &ty);
            assert!(
                result.unwrap_err().contains("interval not supported"),
                "{ty}"
            );
        }
        let (_, result) = encode(&value, &Type::MONEY);
        assert!(
            result
                .unwrap_err()
                .contains("pass a value of it as a string")
        );
    }

    #[test]
    fn interval_arrays_decode_element_wise() {
        let value = RowValue::Array(vec![
            RowValue::Interval {
                months: 1,
                days: 2,
                micros: 3,
            },
            RowValue::PVal(PValue::Null),
        ]);
        let (format, bytes) = encode(&value, &Type::INTERVAL_ARRAY);
        assert_eq!(format, "binary");
        let decoded = RowValue::from_sql(&Type::INTERVAL_ARRAY, &bytes.unwrap().unwrap()).unwrap();
        let RowValue::Array(items) = decoded else {
            panic!("{decoded:?}")
        };
        assert!(matches!(
            items[..],
            [
                RowValue::Interval {
                    months: 1,
                    days: 2,
                    micros: 3
                },
                RowValue::PVal(PValue::Null)
            ]
        ));
    }

    #[test]
    fn the_core_decodes_the_types_it_knows_in_binary() {
        for ty in [
            Type::INT4,
            Type::INT8,
            Type::TEXT,
            Type::BPCHAR,
            extension_type("citext"),
            Type::INTERVAL,
            Type::NUMERIC,
            Type::UUID,
            Type::INT8_ARRAY,
            Type::INTERVAL_ARRAY,
            Type::BPCHAR_ARRAY,
            array_of(extension_type("citext")),
            domain(Type::INT4),
            array_of(domain(Type::INT8)),
        ] {
            assert!(decodes(&ty), "{ty}");
        }
        for ty in [
            Type::MONEY,
            Type::TIMETZ,
            Type::INT4_RANGE,
            Type::BIT,
            Type::VARBIT,
            Type::XML,
            Type::TS_VECTOR,
            Type::VOID,
            Type::MONEY_ARRAY,
            Type::INT4_RANGE_ARRAY,
            extension_type("hstore"),
            domain(Type::MONEY),
        ] {
            assert!(!decodes(&ty), "{ty}");
        }
    }

    #[test]
    fn a_query_asks_for_text_only_for_the_columns_the_core_cannot_decode() {
        assert_eq!(
            formats_for([Type::INT8, Type::INTERVAL, Type::TEXT].iter()),
            None
        );
        assert_eq!(formats_for([].iter()), None);
        assert_eq!(
            formats_for(
                [
                    Type::INT8,
                    Type::MONEY,
                    Type::INT4_RANGE_ARRAY,
                    Type::BPCHAR
                ]
                .iter()
            ),
            Some(vec![
                ResultFormat::Binary,
                ResultFormat::Text,
                ResultFormat::Text,
                ResultFormat::Binary
            ])
        );
    }

    #[test]
    fn a_string_goes_as_text_to_a_type_the_core_cannot_encode() {
        for ty in [
            Type::MONEY,
            Type::TIMETZ,
            Type::INT4_RANGE,
            Type::BIT,
            Type::XML,
            Type::TS_VECTOR,
            extension_type("hstore"),
            domain(Type::MONEY),
            // The server parses all an interval's forms.
            Type::INTERVAL,
            domain(Type::INTERVAL),
        ] {
            let (format, bytes) = encode(&string("some text"), &ty);
            assert_eq!(format, "text", "{ty}");
            assert_eq!(bytes.unwrap().unwrap(), b"some text", "{ty}");
        }
        // Text-like types the core knows take it in binary, which is the same.
        for ty in [
            Type::TEXT,
            Type::BPCHAR,
            extension_type("citext"),
            domain(Type::TEXT),
        ] {
            let (format, bytes) = encode(&string("ab"), &ty);
            assert_eq!(format, "binary", "{ty}");
            assert_eq!(bytes.unwrap().unwrap(), b"ab", "{ty}");
        }
        // A type the core knows still refuses a string it can't take.
        let (format, result) = encode(&string("42"), &Type::INT4);
        assert_eq!(format, "binary");
        assert!(result.unwrap_err().contains("string not supported"));
    }

    #[test]
    fn a_type_the_core_cannot_encode_takes_only_a_string_or_null() {
        let (_, result) = encode(&RowValue::PVal(PValue::Null), &Type::MONEY);
        assert_eq!(result, Ok(None));
        for value in [
            RowValue::PVal(PValue::Number(5.into())),
            RowValue::PVal(PValue::Bool(true)),
            RowValue::Bytes(vec![1]),
            RowValue::Date(chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()),
        ] {
            let (_, result) = encode(&value, &Type::MONEY);
            assert!(
                result
                    .unwrap_err()
                    .contains("pass a value of it as a string"),
                "{value:?}"
            );
        }
        // Not a string bound as JSON's null, which a JSON column still gets.
        let (_, result) = encode(&RowValue::PVal(PValue::Null), &Type::JSONB);
        assert_eq!(result, Ok(Some(b"\x01null".to_vec())));
    }

    #[test]
    fn a_number_goes_to_a_domain_as_to_its_base_type() {
        let (format, bytes) = encode(
            &RowValue::PVal(PValue::Number(7.into())),
            &domain(Type::INT4),
        );
        assert_eq!(format, "binary");
        assert_eq!(bytes.unwrap().unwrap(), 7i32.to_be_bytes());
    }

    #[test]
    fn strings_go_as_an_arrays_text_to_an_array_the_core_cannot_encode() {
        let value = RowValue::PVal(PValue::Array(vec![
            PValue::String("[1,2)".to_string()),
            PValue::Null,
            PValue::String(r#"a "quoted" \ one"#.to_string()),
        ]));
        for ty in [
            Type::INT4_RANGE_ARRAY,
            Type::INTERVAL_ARRAY,
            array_of(domain(Type::MONEY)),
        ] {
            let (format, bytes) = encode(&value, &ty);
            assert_eq!(format, "text", "{ty}");
            assert_eq!(
                String::from_utf8(bytes.unwrap().unwrap()).unwrap(),
                r#"{"[1,2)",NULL,"a \"quoted\" \\ one"}"#,
                "{ty}"
            );
        }
        let nested = RowValue::PVal(PValue::Array(vec![
            PValue::Array(vec![PValue::String("1".into()), PValue::String("2".into())]),
            PValue::Array(vec![]),
        ]));
        let (format, bytes) = encode(&nested, &Type::MONEY_ARRAY);
        assert_eq!(format, "text");
        assert_eq!(bytes.unwrap().unwrap(), br#"{{"1","2"},{}}"#);
        // box's elements are separated by semicolons.
        let boxes = RowValue::PVal(PValue::Array(vec![
            PValue::String("(1,1),(0,0)".into()),
            PValue::String("(2,2),(1,1)".into()),
        ]));
        let (_, bytes) = encode(&boxes, &Type::BOX_ARRAY);
        assert_eq!(bytes.unwrap().unwrap(), br#"{"(1,1),(0,0)";"(2,2),(1,1)"}"#);
    }

    #[test]
    fn an_array_takes_strings_or_none() {
        let mixed = RowValue::Array(vec![
            RowValue::Interval {
                months: 1,
                days: 0,
                micros: 0,
            },
            string("1 day"),
        ]);
        let (format, result) = encode(&mixed, &Type::INTERVAL_ARRAY);
        assert_eq!(format, "binary");
        assert!(
            result
                .unwrap_err()
                .contains("not strings among other values")
        );

        let mixed = RowValue::PVal(PValue::Array(vec![
            PValue::String("1 day".into()),
            PValue::Number(1.into()),
        ]));
        let (_, result) = encode(&mixed, &Type::INTERVAL_ARRAY);
        assert!(
            result
                .unwrap_err()
                .contains("not strings among other values")
        );
        let (_, result) = encode(&mixed, &Type::MONEY_ARRAY);
        assert!(
            result
                .unwrap_err()
                .contains("pass a value of it as a string")
        );
    }

    #[test]
    fn an_array_to_a_type_that_is_not_one_errors_rather_than_panics() {
        let value = RowValue::PVal(PValue::Array(vec![PValue::Number(1.into())]));
        let (_, result) = encode(&value, &Type::TEXT);
        assert!(result.unwrap_err().contains("array not supported"));
    }

    #[test]
    fn bpchar_and_citext_decode_as_strings() {
        for ty in [Type::BPCHAR, extension_type("citext")] {
            assert!(matches!(
                RowValue::from_sql(&ty, b"ab  ").unwrap(),
                RowValue::PVal(PValue::String(s)) if s == "ab  "
            ));
        }
    }

    fn texts(value: RowValue) -> serde_json::Value {
        match value {
            RowValue::PVal(PValue::Null) => serde_json::Value::Null,
            RowValue::PVal(PValue::String(s)) => s.into(),
            RowValue::Array(items) => items.into_iter().map(texts).collect(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_text_column_is_its_text() {
        assert_eq!(
            texts(from_text(&Type::MONEY, Some(b"$1.50")).unwrap()),
            json!("$1.50")
        );
        assert_eq!(texts(from_text(&Type::MONEY, None).unwrap()), json!(null));
        assert!(from_text(&Type::MONEY, Some(&[0xff])).is_err());
    }

    #[test]
    fn a_text_array_column_is_an_array_of_its_elements_text() {
        let parse = |ty: &Type, text: &str| texts(from_text(ty, Some(text.as_bytes())).unwrap());
        let ty = Type::INT4_RANGE_ARRAY;
        assert_eq!(parse(&ty, "{}"), json!([]));
        assert_eq!(
            parse(&ty, r#"{"[1,3)",NULL,"NULL",empty, a b ,"x\"y\\z",w\,v}"#),
            json!(["[1,3)", null, "NULL", "empty", "a b", "x\"y\\z", "w,v"])
        );
        assert_eq!(
            parse(&ty, "{{1,2},{3,NULL}}"),
            json!([["1", "2"], ["3", null]])
        );
        assert_eq!(parse(&ty, "[0:1]={a,b}"), json!(["a", "b"]));
        assert_eq!(
            parse(&Type::BOX_ARRAY, "{(1,1),(0,0);(2,2),(1,1)}"),
            json!(["(1,1),(0,0)", "(2,2),(1,1)"])
        );
        for malformed in ["", "a,b", "{a,b", "{\"a}", "{a}x", "{a,,b}x", "[0:1"] {
            assert!(
                from_text(&ty, Some(malformed.as_bytes())).is_err(),
                "{malformed}"
            );
        }
    }

    #[test]
    fn test_rowvalue_array_to_non_array_type_errors() {
        let value = RowValue::Array(vec![RowValue::Bytes(vec![1])]);
        let result = value.to_sql_checked(&Type::TEXT, &mut BytesMut::new());
        assert!(result.is_err());
    }

    /// Every case as Postgres 18 writes it with `IntervalStyle` `iso_8601`.
    #[test]
    fn intervals_format_as_postgres_writes_iso_8601() {
        let cases: &[(i32, i32, i64, &str)] = &[
            (0, 0, 0, "PT0S"),
            (14, 3, 14_706_500_000, "P1Y2M3DT4H5M6.5S"),
            (1, -2, 0, "P1M-2D"),
            (0, -1, 7_200_000_000, "P-1DT2H"),
            (-14, 0, 0, "P-1Y-2M"),
            (0, 0, 1, "PT0.000001S"),
            (0, 0, -500_000, "PT-0.5S"),
            (0, 0, -5_250_000, "PT-5.25S"),
            (0, 0, 90_000_000_000, "PT25H"),
            (0, 1, 0, "P1D"),
            (-3, 0, 0, "P-3M"),
            (14, 0, 0, "P1Y2M"),
            (0, 0, 60_000_000, "PT1M"),
            (0, 0, -5_400_000_000, "PT-1H-30M"),
            (11, 0, 0, "P11M"),
            (2_136_000_000, 0, 0, "P178000000Y"),
            (0, 0, i64::MAX, "PT2562047788H54.775807S"),
            (0, 0, -i64::MAX, "PT-2562047788H-54.775807S"),
            (0, 0, 1_000_000, "PT1S"),
            (0, 0, -1_000_000, "PT-1S"),
            (1, 0, 1, "P1MT0.000001S"),
            (0, 0, -3_600_000_001, "PT-1H-0.000001S"),
            (0, 0, 3_600_120_000, "PT1H0.12S"),
            (i32::MAX, i32::MAX, i64::MAX, "infinity"),
            (i32::MIN, i32::MIN, i64::MIN, "-infinity"),
        ];
        for &(months, days, micros, want) in cases {
            assert_eq!(
                interval_iso8601(months, days, micros),
                want,
                "{months} months {days} days {micros} µs"
            );
        }
    }
}
