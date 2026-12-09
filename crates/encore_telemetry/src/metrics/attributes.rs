//! Attribute sets: hashed and compared regardless of order; and encoded
//! attributes, as hosts pass them.
//!
//! # Encoded attributes
//!
//! A host passes a measurement's attributes as the UTF-8 text of one JSON
//! object, each member an attribute:
//!
//! - a string is a string attribute, `true` and `false` a bool;
//! - a number written without fraction or exponent and within `i64` is an
//!   `i64`, any other number an `f64` (`1` is an `i64`, `1.0` and `1e0`
//!   are `f64`s);
//! - an array of strings, of bools, or of numbers is an array attribute,
//!   of `i64`s when every number is one, else of `f64`s;
//! - `null`, an object, an empty or mixed array is no attribute;
//! - a repeated key takes its last value.
//!
//! Empty text is no attributes, as `{}` is.
//!
//! An instrument finds a measurement's series by the text's bytes, without
//! parsing it, and parses it only for a text it has not seen. Equal sets
//! are one series whatever their text, but a host encoding equal sets to
//! equal bytes (the same keys in the same order, the same spelling of each
//! value) takes the fast path every time; its encoder must be
//! deterministic.

use std::hash::{Hash, Hasher};

use opentelemetry::{Array, KeyValue, StringValue, Value};
use rustc_hash::FxHasher;

/// A hash of `attrs` that ignores their order: the sum of each attribute's
/// own.
pub(super) fn hash(attrs: &[KeyValue]) -> u64 {
    attrs.iter().fold(0u64, |sum, kv| {
        let mut h = FxHasher::default();
        kv.hash(&mut h);
        sum.wrapping_add(mix(h.finish()))
    })
}

/// splitmix64's finalizer, spreading each attribute's hash before summing.
fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

/// Whether `attrs` holds the attributes of `set`, which has unique keys, in
/// any order.
pub(super) fn same(set: &[KeyValue], attrs: &[KeyValue]) -> bool {
    if set.len() != attrs.len() {
        return false;
    }
    // Usually recorded in the order first seen.
    if set.iter().zip(attrs).all(|(a, b)| same_kv(a, b)) {
        return true;
    }
    set.iter().all(|a| attrs.iter().any(|b| same_kv(a, b)))
}

/// `a == b`, with floats equal when their bits are.
fn same_kv(a: &KeyValue, b: &KeyValue) -> bool {
    if a.key != b.key {
        return false;
    }
    match (&a.value, &b.value) {
        (Value::F64(x), Value::F64(y)) => x.to_bits() == y.to_bits(),
        (Value::Array(Array::F64(x)), Value::Array(Array::F64(y))) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| x.to_bits() == y.to_bits())
        }
        (x, y) => x == y,
    }
}

/// `attrs` with unique keys, in the order first seen; a repeated key takes
/// its last value.
pub(super) fn canonical(attrs: &[KeyValue]) -> Box<[KeyValue]> {
    let mut set: Vec<KeyValue> = Vec::with_capacity(attrs.len());
    for kv in attrs {
        match set.iter_mut().find(|s| s.key == kv.key) {
            Some(s) => s.value = kv.value.clone(),
            None => set.push(kv.clone()),
        }
    }
    set.into_boxed_slice()
}

/// Whether a key appears more than once in `attrs`.
pub(super) fn repeats_keys(attrs: &[KeyValue]) -> bool {
    (1..attrs.len()).any(|i| attrs[..i].iter().any(|kv| kv.key == attrs[i].key))
}

/// A hash of encoded attributes' bytes.
pub(super) fn hash_encoded(encoded: &[u8]) -> u64 {
    let mut h = FxHasher::default();
    h.write(encoded);
    h.finish()
}

/// Encoded attributes that are not a JSON object.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("encoded attributes are not a JSON object: {0}")]
pub struct DecodeError(String);

/// The attributes `encoded` holds, as the module documents them.
pub fn decode(encoded: &[u8]) -> Result<Vec<KeyValue>, DecodeError> {
    if encoded.is_empty() {
        return Ok(Vec::new());
    }
    let object: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(encoded).map_err(|e| DecodeError(e.to_string()))?;
    Ok(object
        .into_iter()
        .filter_map(|(k, v)| Some(KeyValue::new(k, value(v)?)))
        .collect())
}

fn value(v: serde_json::Value) -> Option<Value> {
    use serde_json::Value as J;
    Some(match v {
        J::String(s) => Value::from(s),
        J::Bool(b) => Value::Bool(b),
        J::Number(n) => match n.as_i64() {
            Some(i) => Value::I64(i),
            None => Value::F64(n.as_f64()?),
        },
        J::Array(items) => Value::Array(array(items)?),
        J::Null | J::Object(_) => return None,
    })
}

fn array(items: Vec<serde_json::Value>) -> Option<Array> {
    use serde_json::Value as J;
    Some(match items.first()? {
        J::String(_) => Array::String(
            items
                .into_iter()
                .map(|v| match v {
                    J::String(s) => Some(StringValue::from(s)),
                    _ => None,
                })
                .collect::<Option<_>>()?,
        ),
        J::Bool(_) => Array::Bool(
            items
                .iter()
                .map(serde_json::Value::as_bool)
                .collect::<Option<_>>()?,
        ),
        J::Number(_) => {
            let ints: Option<Vec<i64>> = items.iter().map(|v| v.as_i64()).collect();
            match ints {
                Some(ints) => Array::I64(ints),
                None => Array::F64(
                    items
                        .iter()
                        .map(serde_json::Value::as_f64)
                        .collect::<Option<_>>()?,
                ),
            }
        }
        J::Null | J::Array(_) | J::Object(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sorted(mut attrs: Vec<KeyValue>) -> Vec<KeyValue> {
        attrs.sort_by(|a, b| a.key.cmp(&b.key));
        attrs
    }

    #[test]
    fn encoded_attributes_decode_by_json_type() {
        let attrs = decode(
            br#"{"s":"x","b":true,"i":-3,"f":1.0,"e":1e3,"big":18446744073709551615,
                "sa":["a","b"],"ba":[false],"ia":[1,2],"fa":[1,2.5],
                "null":null,"o":{},"empty":[],"mixed":[1,"a"]}"#,
        )
        .unwrap();
        assert_eq!(
            sorted(attrs),
            [
                KeyValue::new("b", true),
                KeyValue::new("ba", Value::Array(Array::Bool(vec![false]))),
                KeyValue::new("big", 18446744073709551615.0),
                KeyValue::new("e", 1000.0),
                KeyValue::new("f", 1.0),
                KeyValue::new("fa", Value::Array(Array::F64(vec![1.0, 2.5]))),
                KeyValue::new("i", -3),
                KeyValue::new("ia", Value::Array(Array::I64(vec![1, 2]))),
                KeyValue::new("s", "x"),
                KeyValue::new(
                    "sa",
                    Value::Array(Array::String(vec!["a".into(), "b".into()]))
                ),
            ]
        );
        assert_eq!(decode(b"").unwrap(), []);
        assert_eq!(decode(b"{}").unwrap(), []);
        assert_eq!(
            decode(br#"{"a":1,"a":2}"#).unwrap(),
            [KeyValue::new("a", 2)]
        );
        assert!(decode(b"[1]").is_err());
        assert!(decode(b"{").is_err());
    }

    #[test]
    fn order_does_not_matter() {
        let a = [KeyValue::new("a", 1), KeyValue::new("b", "x")];
        let b = [KeyValue::new("b", "x"), KeyValue::new("a", 1)];
        assert_eq!(hash(&a), hash(&b));
        assert!(same(&a, &b));
        assert!(!same(&a, &[KeyValue::new("a", 1), KeyValue::new("b", "y")]));
        assert!(!same(&a, &[KeyValue::new("a", 1)]));
    }

    #[test]
    fn repeated_keys_do_not_match_a_set() {
        let set = [KeyValue::new("a", 1), KeyValue::new("b", 2)];
        assert!(!same(&set, &[KeyValue::new("a", 1), KeyValue::new("a", 1)]));
        let attrs = [
            KeyValue::new("a", 1),
            KeyValue::new("b", 2),
            KeyValue::new("a", 3),
        ];
        assert_eq!(
            canonical(&attrs)[..],
            [KeyValue::new("a", 3), KeyValue::new("b", 2)]
        );
    }

    #[test]
    fn nan_values_are_equal() {
        let a = [KeyValue::new("f", f64::NAN)];
        assert!(same(&a, &a.clone()));
        assert_eq!(hash(&a), hash(&a.clone()));
    }
}
