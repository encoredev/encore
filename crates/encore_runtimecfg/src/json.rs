//! Readers for the fields of a runtime config written as JSON that serde
//! can't read as prost generates them. The generator (`cargo xtask
//! generate-sdk-protos`, in xtask/src/protos.rs) attaches them with
//! `#[serde(deserialize_with)]`:
//!
//! - an enum, which prost holds as an `i32`, is written as its variant's name
//!   in snake_case (`"development"`) or as its number;
//! - `bytes` are written in standard base64, as Go's `encoding/json` writes a
//!   `[]byte` and protobuf's JSON mapping writes bytes;
//! - a `google.protobuf.Duration` is written as seconds with an `s` (`"1.5s"`)
//!   and a `google.protobuf.Timestamp` in RFC 3339, as in protobuf's JSON
//!   mapping.
//!
//! The functions here read a field that holds one value; those in
//! [`optional`] and [`repeated`] read an `Option` and a `Vec` of them.

use base64::Engine;
use serde::de::{Deserialize, Deserializer, Error};

/// An enum written by name or by number.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum Enumeration<E> {
    Number(i32),
    Name(E),
}

pub(crate) fn enumeration<'de, E, D>(d: D) -> Result<i32, D::Error>
where
    E: Deserialize<'de> + Into<i32>,
    D: Deserializer<'de>,
{
    // The untagged enum's own error says only that no variant matched.
    match Enumeration::<E>::deserialize(d) {
        Ok(Enumeration::Number(n)) => Ok(n),
        Ok(Enumeration::Name(e)) => Ok(e.into()),
        Err(_) => {
            let name = std::any::type_name::<E>();
            let name = name.split_once("::pb::").map_or(name, |(_, n)| n);
            Err(D::Error::custom(format!(
                "expected a variant of {name}: its name in snake_case, or its number"
            )))
        }
    }
}

pub(crate) fn bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
    let encoded = String::deserialize(d)?;
    base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|err| D::Error::custom(format!("bytes must be standard base64: {err}")))
}

pub(crate) fn duration<'de, D: Deserializer<'de>>(d: D) -> Result<prost_types::Duration, D::Error> {
    let s = String::deserialize(d)?;
    s.parse()
        .map_err(|_| D::Error::custom(format!("{s:?} is not a duration such as \"1.5s\"")))
}

pub(crate) fn timestamp<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<prost_types::Timestamp, D::Error> {
    let s = String::deserialize(d)?;
    s.parse()
        .map_err(|_| D::Error::custom(format!("{s:?} is not an RFC 3339 timestamp")))
}

/// Reads a field holding one value of a reader's type, or `null`.
struct One<T>(T);

macro_rules! one {
    ($name:ident, $ty:ty) => {
        impl<'de> Deserialize<'de> for One<$ty> {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                super::$name(d).map(One)
            }
        }
    };
}

/// Readers of a field that holds an `Option`: a message field, or an
/// explicitly optional scalar. `null` is the same as leaving it out.
///
/// The generator picks a reader by each field's shape; those no field has today
/// are kept, so that a field of that shape added later compiles.
#[allow(dead_code)]
pub(crate) mod optional {
    use super::*;

    one!(bytes, Vec<u8>);
    one!(duration, prost_types::Duration);
    one!(timestamp, prost_types::Timestamp);

    pub(crate) fn enumeration<'de, E, D>(d: D) -> Result<Option<i32>, D::Error>
    where
        E: Deserialize<'de> + Into<i32>,
        D: Deserializer<'de>,
    {
        Option::<Enumerated<E>>::deserialize(d).map(|v| v.map(|e| e.0))
    }

    pub(crate) fn bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        Option::<One<Vec<u8>>>::deserialize(d).map(|v| v.map(|o| o.0))
    }

    pub(crate) fn duration<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<prost_types::Duration>, D::Error> {
        Option::<One<prost_types::Duration>>::deserialize(d).map(|v| v.map(|o| o.0))
    }

    pub(crate) fn timestamp<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<prost_types::Timestamp>, D::Error> {
        Option::<One<prost_types::Timestamp>>::deserialize(d).map(|v| v.map(|o| o.0))
    }
}

/// Readers of a repeated field.
#[allow(dead_code)]
pub(crate) mod repeated {
    use super::*;

    pub(crate) fn enumeration<'de, E, D>(d: D) -> Result<Vec<i32>, D::Error>
    where
        E: Deserialize<'de> + Into<i32>,
        D: Deserializer<'de>,
    {
        Vec::<Enumerated<E>>::deserialize(d).map(|v| v.into_iter().map(|e| e.0).collect())
    }

    pub(crate) fn bytes<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Vec<u8>>, D::Error> {
        Vec::<One<Vec<u8>>>::deserialize(d).map(|v| v.into_iter().map(|o| o.0).collect())
    }

    pub(crate) fn duration<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<prost_types::Duration>, D::Error> {
        Vec::<One<prost_types::Duration>>::deserialize(d)
            .map(|v| v.into_iter().map(|o| o.0).collect())
    }

    pub(crate) fn timestamp<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<prost_types::Timestamp>, D::Error> {
        Vec::<One<prost_types::Timestamp>>::deserialize(d)
            .map(|v| v.into_iter().map(|o| o.0).collect())
    }
}

/// One enum value, read as [`enumeration`] reads it.
struct Enumerated<E>(i32, std::marker::PhantomData<E>);

impl<'de, E: Deserialize<'de> + Into<i32>> Deserialize<'de> for Enumerated<E> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        enumeration::<E, D>(d).map(|n| Enumerated(n, std::marker::PhantomData))
    }
}
