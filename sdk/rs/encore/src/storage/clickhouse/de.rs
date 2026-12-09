//! Reading rows into Rust values through serde: a row by its columns' names,
//! a column by its [`Value`].

use std::fmt;

use chrono::{DateTime, SecondsFormat, Utc};
use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer as _, EnumAccess, IntoDeserializer,
    MapAccess, SeqAccess, VariantAccess, Visitor,
};

use super::{Column, Value};

/// Why a row or a value could not be read as the type asked for.
#[derive(Debug)]
pub(super) struct DeError(pub(super) String);

impl fmt::Display for DeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DeError {}

impl de::Error for DeError {
    fn custom<T: fmt::Display>(msg: T) -> Self {
        DeError(msg.to_string())
    }
}

/// Reads a row: a struct or map by column name, a tuple by position, and
/// anything else from the row's one column.
pub(super) fn from_row<T: DeserializeOwned>(
    columns: &[Column],
    values: Vec<Value>,
) -> Result<T, DeError> {
    T::deserialize(RowDe { columns, values })
}

/// Reads one value.
pub(super) fn from_value<T: DeserializeOwned>(value: Value) -> Result<T, DeError> {
    T::deserialize(ValueDe(value))
}

struct RowDe<'a> {
    columns: &'a [Column],
    values: Vec<Value>,
}

impl RowDe<'_> {
    /// The row's one column, for a type that is no struct, map or tuple.
    fn single(self, what: &str) -> Result<ValueDe, DeError> {
        if self.values.len() == 1 {
            Ok(ValueDe(self.values.into_iter().next().expect("one value")))
        } else {
            Err(DeError(format!(
                "a row of {} columns can't be read as {what}: read it into a struct, a map or a \
                 tuple, or select one column",
                self.values.len()
            )))
        }
    }

    fn visit_map<'de, V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        let mut map = RowMap {
            entries: self.columns.iter().zip(self.values),
            value: None,
        };
        visitor.visit_map(&mut map)
    }
}

macro_rules! single {
    ($($method:ident => $what:literal),* $(,)?) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
                let column = self.columns.first().map(|c| c.name.clone()).unwrap_or_default();
                self.single($what)?.$method(visitor).map_err(|e| in_column(&column, e))
            }
        )*
    };
}

impl<'de> de::Deserializer<'de> for RowDe<'_> {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.visit_map(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.visit_map(visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DeError> {
        self.visit_map(visitor)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        visit_seq(self.values, visitor)
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, DeError> {
        visit_seq(self.values, visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, DeError> {
        visit_seq(self.values, visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, DeError> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        // A row is there; a one-column row's NULL is `None`.
        if self.values.len() == 1 && self.values[0] == Value::Null {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        visitor.visit_unit()
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DeError> {
        self.single("an enum")?
            .deserialize_enum(name, variants, visitor)
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, DeError> {
        visitor.visit_unit()
    }

    single! {
        deserialize_bool => "a bool",
        deserialize_i8 => "an integer",
        deserialize_i16 => "an integer",
        deserialize_i32 => "an integer",
        deserialize_i64 => "an integer",
        deserialize_i128 => "an integer",
        deserialize_u8 => "an integer",
        deserialize_u16 => "an integer",
        deserialize_u32 => "an integer",
        deserialize_u64 => "an integer",
        deserialize_u128 => "an integer",
        deserialize_f32 => "a float",
        deserialize_f64 => "a float",
        deserialize_char => "a char",
        deserialize_str => "a string",
        deserialize_string => "a string",
        deserialize_bytes => "bytes",
        deserialize_byte_buf => "bytes",
        deserialize_unit => "a unit",
        deserialize_identifier => "an identifier",
    }
}

/// A row's columns as a map's entries, the column's name naming the value in
/// an error.
struct RowMap<'a, I> {
    entries: I,
    value: Option<(&'a str, Value)>,
}

impl<'de, 'a, I: Iterator<Item = (&'a Column, Value)>> MapAccess<'de> for RowMap<'a, I> {
    type Error = DeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, DeError> {
        let Some((column, value)) = self.entries.next() else {
            return Ok(None);
        };
        self.value = Some((&column.name, value));
        let key: de::value::StrDeserializer<'_, DeError> = column.name.as_str().into_deserializer();
        seed.deserialize(key).map(Some)
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, DeError> {
        let (name, value) = self
            .value
            .take()
            .ok_or_else(|| DeError("a value was asked for before its column".into()))?;
        seed.deserialize(ValueDe(value))
            .map_err(|e| in_column(name, e))
    }

    fn size_hint(&self) -> Option<usize> {
        self.entries.size_hint().1
    }
}

/// `err`, of the column `name`.
fn in_column(name: &str, err: DeError) -> DeError {
    DeError(format!("column {name:?}: {}", err.0))
}

/// Visits `values` as a sequence, all of which the visitor must take: a
/// tuple's length is the row's, or the array's.
fn visit_seq<'de, V: Visitor<'de>>(values: Vec<Value>, visitor: V) -> Result<V::Value, DeError> {
    let len = values.len();
    let mut seq = Seq {
        values: values.into_iter(),
        taken: 0,
    };
    let out = visitor.visit_seq(&mut seq)?;
    if seq.values.len() > 0 {
        return Err(de::Error::invalid_length(
            len,
            &format!("{}", seq.taken).as_str(),
        ));
    }
    Ok(out)
}

struct Seq {
    values: std::vec::IntoIter<Value>,
    taken: usize,
}

impl<'de> SeqAccess<'de> for Seq {
    type Error = DeError;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, DeError> {
        let Some(value) = self.values.next() else {
            return Ok(None);
        };
        self.taken += 1;
        seed.deserialize(ValueDe(value)).map(Some)
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.values.len())
    }
}

struct Entries {
    entries: std::vec::IntoIter<(Value, Value)>,
    value: Option<Value>,
}

impl<'de> MapAccess<'de> for Entries {
    type Error = DeError;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, DeError> {
        let Some((key, value)) = self.entries.next() else {
            return Ok(None);
        };
        self.value = Some(value);
        seed.deserialize(ValueDe(key)).map(Some)
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(&mut self, seed: S) -> Result<S::Value, DeError> {
        let value = self
            .value
            .take()
            .ok_or_else(|| DeError("a value was asked for before its key".into()))?;
        seed.deserialize(ValueDe(value))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.entries.len())
    }
}

/// A value, read as what is asked for where it has that form, and otherwise
/// as what it is.
struct ValueDe(Value);

/// A timestamp's RFC 3339 text in UTC, which `chrono`'s `DateTime` types
/// read.
fn timestamp_text(v: &Value) -> Option<String> {
    let (secs, nanos) = v.epoch()?;
    let t = DateTime::<Utc>::from_timestamp(secs, nanos)?;
    Some(t.to_rfc3339_opts(SecondsFormat::AutoSi, true))
}

/// A scalar's text, as a string is asked for: `None` for what has none.
fn text(v: Value) -> Result<String, Value> {
    Ok(match v {
        Value::String(b) => match String::from_utf8(b) {
            Ok(s) => s,
            Err(e) => return Err(Value::String(e.into_bytes())),
        },
        Value::Decimal(s) | Value::BigInt(s) | Value::Enum(s) | Value::Json(s) => s,
        Value::DateTime { .. } | Value::DateTime64 { .. } => match timestamp_text(&v) {
            Some(s) => s,
            None => return Err(v),
        },
        Value::Uuid(u) => u.hyphenated().to_string(),
        Value::Date(_) | Value::Ipv4(_) | Value::Ipv6(_) => v.display_text(),
        Value::Bool(_)
        | Value::Int(_)
        | Value::UInt(_)
        | Value::Int128(_)
        | Value::UInt128(_)
        | Value::Float32(_)
        | Value::Float64(_)
        | Value::Time(_)
        | Value::Time64 { .. } => v.display_text(),
        Value::Null | Value::Array(_) | Value::Tuple(_) | Value::Map(_) => return Err(v),
    })
}

/// What a value is, for an error.
fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "NULL",
        Value::Bool(_) => "a Bool",
        Value::Int(_) | Value::UInt(_) | Value::Int128(_) | Value::UInt128(_) => "an integer",
        Value::BigInt(_) => "a 256-bit integer",
        Value::Float32(_) | Value::Float64(_) => "a float",
        Value::Decimal(_) => "a Decimal",
        Value::String(_) => "a String",
        Value::Uuid(_) => "a UUID",
        Value::Date(_) => "a Date",
        Value::DateTime { .. } | Value::DateTime64 { .. } => "a DateTime",
        Value::Time(_) | Value::Time64 { .. } => "a Time",
        Value::Enum(_) => "an Enum",
        Value::Ipv4(_) => "an IPv4",
        Value::Ipv6(_) => "an IPv6",
        Value::Array(_) => "an Array",
        Value::Tuple(_) => "a Tuple",
        Value::Map(_) => "a Map",
        Value::Json(_) => "a JSON",
    }
}

fn mismatch(v: &Value, want: &str) -> DeError {
    DeError(format!("{} can't be read as {want}", kind(v)))
}

fn json_err(e: serde_json::Error) -> DeError {
    DeError(format!("JSON: {e}"))
}

/// A JSON column's text, parsed: what is read from it is then owned.
fn json(text: &str) -> Result<serde_json::Value, DeError> {
    serde_json::from_str(text).map_err(json_err)
}

/// The integer a value is read as where an integer is asked for, beside the
/// integers themselves: a big integer's or decimal's text if whole, a
/// timestamp's Unix seconds, a date's days since 1970-01-01, and a `Time64`'s
/// whole seconds.
fn as_i128(v: &Value) -> Option<i128> {
    match v {
        Value::BigInt(s) | Value::Decimal(s) => s.parse().ok(),
        Value::DateTime { .. } | Value::DateTime64 { .. } => v.epoch().map(|(s, _)| s.into()),
        Value::Date(d) => Some((*d).into()),
        Value::Time64 { ticks, precision } => {
            Some(i128::from(*ticks) / 10i128.checked_pow(u32::from(*precision))?)
        }
        _ => None,
    }
}

/// The float a value is read as where a float is asked for, beside the
/// numbers: a decimal's or big integer's text, a timestamp's Unix seconds
/// with their fraction, and a `Time64`'s seconds.
fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::BigInt(s) | Value::Decimal(s) => s.parse().ok(),
        Value::DateTime { .. } | Value::DateTime64 { .. } => {
            v.epoch().map(|(s, n)| s as f64 + f64::from(n) / 1e9)
        }
        Value::Time64 { ticks, precision } => {
            Some(*ticks as f64 / 10f64.powi(i32::from(*precision)))
        }
        _ => None,
    }
}

macro_rules! integer {
    ($($method:ident),* $(,)?) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
                match as_i128(&self.0) {
                    Some(i) => match i64::try_from(i) {
                        Ok(i) => visitor.visit_i64(i),
                        Err(_) => visitor.visit_i128(i),
                    },
                    // Above `i128::MAX`.
                    None => match &self.0 {
                        Value::BigInt(s) | Value::Decimal(s) => match s.parse::<u128>() {
                            Ok(u) => visitor.visit_u128(u),
                            Err(_) => self.deserialize_any(visitor),
                        },
                        _ => self.deserialize_any(visitor),
                    },
                }
            }
        )*
    };
}

impl<'de> de::Deserializer<'de> for ValueDe {
    type Error = DeError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::Null => visitor.visit_unit(),
            Value::Bool(b) => visitor.visit_bool(b),
            Value::Int(i) => visitor.visit_i64(i),
            Value::UInt(i) => visitor.visit_u64(i),
            // Narrowed where they fit: serde's 64-bit visitors take no
            // 128-bit values.
            Value::Int128(i) => match i64::try_from(i) {
                Ok(i) => visitor.visit_i64(i),
                Err(_) => visitor.visit_i128(i),
            },
            Value::UInt128(i) => match u64::try_from(i) {
                Ok(i) => visitor.visit_u64(i),
                Err(_) => visitor.visit_u128(i),
            },
            Value::Float32(f) => visitor.visit_f32(f),
            Value::Float64(f) => visitor.visit_f64(f),
            Value::Time(s) => visitor.visit_i64(s),
            Value::Time64 { .. } => visitor.visit_f64(as_f64(&self.0).unwrap_or_default()),
            Value::String(b) => match String::from_utf8(b) {
                Ok(s) => visitor.visit_string(s),
                Err(e) => visitor.visit_byte_buf(e.into_bytes()),
            },
            Value::Array(items) | Value::Tuple(items) => visit_seq(items, visitor),
            Value::Map(entries) => visitor.visit_map(&mut Entries {
                entries: entries.into_iter(),
                value: None,
            }),
            Value::Json(s) => json(&s)?.deserialize_any(visitor).map_err(json_err),
            v => match text(v) {
                Ok(s) => visitor.visit_string(s),
                Err(v) => Err(mismatch(&v, "a value")),
            },
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::UInt(i @ (0 | 1)) => visitor.visit_bool(i == 1),
            Value::Int(i @ (0 | 1)) => visitor.visit_bool(i == 1),
            v => ValueDe(v).deserialize_any(visitor),
        }
    }

    integer!(
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_i128,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_u128,
    );

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_f64(visitor)
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        match as_f64(&self.0) {
            Some(f) => visitor.visit_f64(f),
            None => self.deserialize_any(visitor),
        }
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_string(visitor)
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_string(visitor)
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        match text(self.0) {
            Ok(s) => visitor.visit_string(s),
            Err(Value::String(_)) => Err(DeError(
                "a String that is not valid UTF-8 can't be read as a string: read it as bytes \
                 (`Vec<u8>` with `serde_bytes`, or `Row::values`)"
                    .into(),
            )),
            Err(v) => ValueDe(v).deserialize_any(visitor),
        }
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_byte_buf(visitor)
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::String(b) => visitor.visit_byte_buf(b),
            Value::Uuid(u) => visitor.visit_bytes(u.as_bytes()),
            Value::Enum(s) | Value::Json(s) | Value::Decimal(s) | Value::BigInt(s) => {
                visitor.visit_byte_buf(s.into_bytes())
            }
            v => ValueDe(v).deserialize_any(visitor),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        match self.0 {
            Value::Null => visitor.visit_none(),
            v => visitor.visit_some(ValueDe(v)),
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_any(visitor)
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, DeError> {
        self.deserialize_any(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value, DeError> {
        match self.0 {
            Value::Json(s) => json(&s)?
                .deserialize_newtype_struct(_name, visitor)
                .map_err(json_err),
            v => visitor.visit_newtype_struct(ValueDe(v)),
        }
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        match self.0 {
            // `Vec<u8>` from a String's bytes.
            Value::String(b) => visit_seq(
                b.into_iter().map(|b| Value::UInt(b.into())).collect(),
                visitor,
            ),
            v => ValueDe(v).deserialize_any(visitor),
        }
    }

    fn deserialize_tuple<V: Visitor<'de>>(
        self,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, DeError> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _len: usize,
        visitor: V,
    ) -> Result<V::Value, DeError> {
        self.deserialize_seq(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_any(visitor)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DeError> {
        // A map's entries by key, a tuple's elements by position (a named
        // tuple's names are not in its values), a JSON object by key.
        self.deserialize_any(visitor)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DeError> {
        match self.0 {
            Value::Json(s) => json(&s)?
                .deserialize_enum(name, variants, visitor)
                .map_err(json_err),
            // `{variant: value}`, as a map with one entry.
            Value::Map(entries) if entries.len() == 1 => {
                let (key, value) = entries.into_iter().next().expect("one entry");
                visitor.visit_enum(Enum {
                    variant: key,
                    value: Some(value),
                })
            }
            v => match text(v) {
                Ok(s) => visitor.visit_enum(Enum {
                    variant: Value::String(s.into_bytes()),
                    value: None,
                }),
                Err(v) => Err(mismatch(&v, "an enum")),
            },
        }
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        self.deserialize_string(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, DeError> {
        visitor.visit_unit()
    }
}

/// An enum's variant: by name, with the value it holds, if any.
struct Enum {
    variant: Value,
    value: Option<Value>,
}

impl<'de> EnumAccess<'de> for Enum {
    type Error = DeError;
    type Variant = Variant;

    fn variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, Variant), DeError> {
        let variant = seed.deserialize(ValueDe(self.variant))?;
        Ok((variant, Variant(self.value)))
    }
}

struct Variant(Option<Value>);

impl<'de> VariantAccess<'de> for Variant {
    type Error = DeError;

    fn unit_variant(self) -> Result<(), DeError> {
        match self.0 {
            None | Some(Value::Null) => Ok(()),
            Some(v) => Err(mismatch(&v, "a unit variant")),
        }
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, DeError> {
        seed.deserialize(ValueDe(self.0.unwrap_or(Value::Null)))
    }

    fn tuple_variant<V: Visitor<'de>>(self, _len: usize, visitor: V) -> Result<V::Value, DeError> {
        ValueDe(self.0.unwrap_or(Value::Null)).deserialize_seq(visitor)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, DeError> {
        ValueDe(self.0.unwrap_or(Value::Null)).deserialize_any(visitor)
    }
}
