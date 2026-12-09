//! Conversions between Rust and Redis values via [`ToRedisArgs`] (for command
//! arguments) and [`FromRedisValue`] (for replies).
//!
//! These traits mirror the [`redis`] crate so application code only needs to
//! depend on `encore`. Blanket implementations cover every type supported by
//! `redis`. To support a custom type, implement [`ToRedisArgs`] and
//! [`FromRedisValue`] from this module.
//!
//! [`redis`]: https://docs.rs/redis/latest/redis/

use encore_sdk_core::cache::redis as rs;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{ErrCode, Error};

pub use rs::{RedisWrite, Value};

/// A Rust type that can be serialized as one or more Redis command arguments
/// (keys, values, or members).
///
/// Automatically implemented for every type supported by `redis`, including
/// integers, floats, `bool`, `&str`, `String`, `&[u8]`, `Vec<u8>`, and slices,
/// `Vec`s, or tuples of those types (each element becomes a separate argument).
pub trait ToRedisArgs {
    /// Writes the value as arguments, each a call to `out.write_arg`.
    fn write_redis_args<W: ?Sized + RedisWrite>(&self, out: &mut W);

    /// The value as arguments.
    fn to_redis_args(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        self.write_redis_args(&mut out);
        out
    }
}

impl<T: rs::ToRedisArgs> ToRedisArgs for T {
    fn write_redis_args<W: ?Sized + RedisWrite>(&self, out: &mut W) {
        rs::ToRedisArgs::write_redis_args(self, out)
    }
}

/// A numeric increment accepted by `incr` and `hincr`.
///
/// `i64` dispatches to `INCRBY` and returns `i64`; `f64` dispatches to
/// `INCRBYFLOAT` and returns `f64`. Only `i64` and `f64` implement this trait
/// so integer and float literals infer unambiguously (for example,
/// `incr("hits", 1)`). Convert other numeric types with `i64::from` or
/// `f64::from`.
pub trait Increment: ToRedisArgs {
    /// What the number is once changed.
    type Reply: FromRedisValue;

    /// Whether the amount is a float.
    const FLOAT: bool;
}

impl Increment for i64 {
    type Reply = i64;
    const FLOAT: bool = false;
}

impl Increment for f64 {
    type Reply = f64;
    const FLOAT: bool = true;
}

/// A Rust type that a Redis reply can be decoded into.
///
/// Automatically implemented for every type supported by `redis`, including
/// integers, floats, `bool`, `String`, `Vec<u8>`, `Option<T>` (`None` for nil),
/// `Vec`s, tuples, maps, and sets. Use `()` to ignore a reply, or [`Value`] to
/// inspect the raw reply.
pub trait FromRedisValue: Sized {
    /// Converts a reply into the type, or says why it cannot be.
    fn from_redis_value(value: Value) -> Result<Self, Error>;
}

impl<T: rs::FromRedisValue> FromRedisValue for T {
    fn from_redis_value(value: Value) -> Result<Self, Error> {
        rs::FromRedisValue::from_redis_value(value).map_err(|err| {
            Error::new(
                ErrCode::Internal,
                format!("failed to decode Redis reply: {err}"),
            )
        })
    }
}

/// Wrapper for storing and retrieving values as JSON:
/// `DB.string().set("user:1", Json(&user))` and
/// `let Json(user): Json<User> = DB.string().get("user:1").await?`.
///
/// A missing key decodes as JSON `null`, so use `Json<Option<T>>` when a key
/// may not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Json<T>(pub T);

impl<T: Serialize> ToRedisArgs for Json<T> {
    fn write_redis_args<W: ?Sized + RedisWrite>(&self, out: &mut W) {
        // A value that cannot be serialized — a map with keys that are not
        // strings — has no argument to be, and an argument cannot fail. It is
        // sent as `null`, which reads back as an error for any type but one
        // that takes it.
        let bytes = serde_json::to_vec(&self.0).unwrap_or_else(|_| b"null".to_vec());
        out.write_arg(&bytes);
    }
}

impl<T: DeserializeOwned> FromRedisValue for Json<T> {
    fn from_redis_value(value: Value) -> Result<Self, Error> {
        let bytes: Vec<u8> = match value {
            Value::Nil => b"null".to_vec(),
            value => FromRedisValue::from_redis_value(value)?,
        };
        // The error says where the JSON is wrong, never what it holds.
        serde_json::from_slice(&bytes).map(Json).map_err(|err| {
            Error::new(
                ErrCode::Internal,
                format!(
                    "failed to decode JSON value: {:?} at line {} column {}",
                    err.classify(),
                    err.line(),
                    err.column()
                ),
            )
        })
    }
}

/// What a blocking pop of one element replies: the key it came from, without
/// the database's prefix, and the element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Popped<V> {
    pub key: String,
    pub value: V,
}

/// What a blocking pop of several elements replies: the key they came from,
/// and the elements, in the order popped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoppedMany<V> {
    pub key: String,
    pub values: Vec<V>,
}

/// What a blocking pop of a sorted set's member replies: the key it came
/// from, the member and its score.
#[derive(Debug, Clone, PartialEq)]
pub struct PoppedScored<M> {
    pub key: String,
    pub member: M,
    pub score: f64,
}

/// What a blocking pop of several of a sorted set's members replies: the key
/// they came from, and each member with its score.
#[derive(Debug, Clone, PartialEq)]
pub struct PoppedScoredMany<M> {
    pub key: String,
    pub members: Vec<(M, f64)>,
}

// Implemented for `redis`'s trait, which `Option` composes with (a nil reply
// is `None`), converting the elements through this crate's, so they can be
// any type it converts, `Json<T>` included.

/// `value` as `T`, by this crate's conversion.
fn element<T: FromRedisValue>(value: Value) -> Result<T, rs::ParsingError> {
    T::from_redis_value(value).map_err(|err| err.message.into())
}

/// The `N` parts of a pop's reply.
fn parts<const N: usize>(value: Value) -> Result<[Value; N], rs::ParsingError> {
    match value {
        Value::Array(items) => items.try_into().map_err(|items: Vec<Value>| {
            format!("expected {N} values in pop reply, got {}", items.len()).into()
        }),
        other => Err(format!("unexpected pop reply: {other:?}").into()),
    }
}

/// The elements of a pop's reply.
fn elements(value: Value) -> Result<Vec<Value>, rs::ParsingError> {
    match value {
        Value::Array(items) => Ok(items),
        other => Err(format!("expected array of elements in pop reply, got {other:?}").into()),
    }
}

impl<V: FromRedisValue> rs::FromRedisValue for Popped<V> {
    fn from_redis_value(value: Value) -> Result<Self, rs::ParsingError> {
        let [key, value] = parts(value)?;
        Ok(Popped {
            key: element(key)?,
            value: element(value)?,
        })
    }
}

impl<V: FromRedisValue> rs::FromRedisValue for PoppedMany<V> {
    fn from_redis_value(value: Value) -> Result<Self, rs::ParsingError> {
        let [key, values] = parts(value)?;
        Ok(PoppedMany {
            key: element(key)?,
            values: elements(values)?
                .into_iter()
                .map(element)
                .collect::<Result<_, _>>()?,
        })
    }
}

impl<M: FromRedisValue> rs::FromRedisValue for PoppedScored<M> {
    fn from_redis_value(value: Value) -> Result<Self, rs::ParsingError> {
        let [key, member, score] = parts(value)?;
        Ok(PoppedScored {
            key: element(key)?,
            member: element(member)?,
            score: element(score)?,
        })
    }
}

impl<M: FromRedisValue> rs::FromRedisValue for PoppedScoredMany<M> {
    fn from_redis_value(value: Value) -> Result<Self, rs::ParsingError> {
        let [key, members] = parts(value)?;
        let members = elements(members)?
            .into_iter()
            .map(|pair| {
                let [member, score] = parts(pair)?;
                Ok((element(member)?, element(score)?))
            })
            .collect::<Result<_, rs::ParsingError>>()?;
        Ok(PoppedScoredMany {
            key: element(key)?,
            members,
        })
    }
}
