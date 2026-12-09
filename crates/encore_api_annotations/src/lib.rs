//! Reading Encore's in-spec API annotations.
//!
//! OpenAPI documents carry an `x-encore` extension object, protobuf files
//! `(encore.*)` custom options. They mark Sensitive Endpoints and Sensitive
//! Values, which the parser reads, and client generation (`encore_clientgen`)
//! too, so the reading rules live here, in a crate of their own: the parser
//! does not depend on client generation, which the daemon runs (encore_parser
//! ADR 0019). Gateway exposure is no spec's to mark: it is a service's
//! `api.expose` rules (encore_parser ADR 0020).

/// A malformed mark. The message is self-contained (it names the offending
/// location in spec terms); callers anchor it to the right file.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct InvalidMark {
    pub message: String,
}

impl InvalidMark {
    fn new(message: impl Into<String>) -> Self {
        InvalidMark {
            message: message.into(),
        }
    }
}

pub mod openapi {
    //! The `x-encore` extension object in OpenAPI documents.
    //!
    //! Valid at the document root, on a path item, and on an operation;
    //! nearest wins. Shape: `x-encore: {"sensitive": bool}`, marking a
    //! Sensitive Endpoint. On a Schema, Parameter, or Header object it marks
    //! a Sensitive Value: `x-encore: {"sensitive": true}`. Unknown keys
    //! inside `x-encore` are rejected — the namespace is ours, and a typo
    //! silently ignored would leave a value unredacted.

    use super::*;

    /// The extension key.
    pub const KEY: &str = "x-encore";

    /// The keys valid in an `x-encore` object, at any level.
    const KEYS: &[&str] = &["sensitive"];

    /// `obj`'s `x-encore` object, checked to hold only `allowed` keys.
    fn extension<'a>(
        obj: &'a serde_json::Map<String, serde_json::Value>,
        allowed: &[&str],
    ) -> Result<Option<&'a serde_json::Map<String, serde_json::Value>>, InvalidMark> {
        let Some(ext) = obj.get(KEY) else {
            return Ok(None);
        };
        let Some(ext) = ext.as_object() else {
            return Err(InvalidMark::new(format!(
                "\"{KEY}\" must be an object like {{\"{}\": true}}",
                allowed[0]
            )));
        };
        let expected = allowed
            .iter()
            .map(|k| format!("\"{k}\""))
            .collect::<Vec<_>>()
            .join(" or ");
        for key in ext.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(InvalidMark::new(format!(
                    "unknown \"{KEY}\" key {key:?} (expected {expected})"
                )));
            }
        }
        Ok(Some(ext))
    }

    /// The `sensitive` value of an `x-encore` object, which must be a bool.
    fn sensitive_key(
        ext: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Option<bool>, InvalidMark> {
        match ext.get("sensitive") {
            None => Ok(None),
            Some(serde_json::Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(InvalidMark::new(format!(
                "\"{KEY}\".sensitive must be true or false"
            ))),
        }
    }

    /// Reads one level's Sensitive Endpoint mark from its JSON object (a
    /// document root, path item, or operation object): `None` when unmarked.
    pub fn sensitive(
        level: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<Option<bool>, InvalidMark> {
        match extension(level, KEYS)? {
            Some(ext) => sensitive_key(ext),
            None => Ok(None),
        }
    }

    /// Whether a Schema, Parameter, or Header object marks a Sensitive Value.
    pub fn sensitive_value(
        obj: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<bool, InvalidMark> {
        match extension(obj, KEYS)? {
            Some(ext) => Ok(sensitive_key(ext)?.unwrap_or(false)),
            None => Ok(false),
        }
    }
}

pub mod grpc {
    //! Encore's protobuf options, declared by `encore/annotations.proto`,
    //! which the Encore parser provides as a built-in import (shadowable by
    //! user roots, like the well-known types).

    /// The import path the annotations file is served under.
    pub const PROTO_IMPORT_PATH: &str = "encore/annotations.proto";

    /// The annotations file's source text, for compilers that need to
    /// resolve the import.
    pub const PROTO_SOURCE: &str = include_str!("../../../proto/encore/annotations.proto");
}

#[cfg(test)]
mod tests {
    mod openapi {
        use crate::openapi::{sensitive, sensitive_value};

        fn obj(json: &str) -> serde_json::Map<String, serde_json::Value> {
            serde_json::from_str(json).unwrap()
        }

        #[test]
        fn reads_sensitive_marks() {
            assert_eq!(sensitive(&obj("{}")).unwrap(), None);
            assert_eq!(sensitive(&obj(r#"{"x-encore": {}}"#)).unwrap(), None);
            assert_eq!(
                sensitive(&obj(r#"{"x-encore": {"sensitive": true}}"#)).unwrap(),
                Some(true)
            );
            assert_eq!(
                sensitive(&obj(r#"{"x-encore": {"sensitive": false}}"#)).unwrap(),
                Some(false)
            );
            let err = sensitive(&obj(r#"{"x-encore": {"sensitive": "yes"}}"#)).unwrap_err();
            assert!(err.message.contains("must be true or false"), "{err}");

            assert!(sensitive_value(&obj(r#"{"x-encore": {"sensitive": true}}"#)).unwrap());
            assert!(!sensitive_value(&obj(r#"{"type": "string"}"#)).unwrap());
            let err = sensitive_value(&obj(r#"{"x-encore": {"sensitive": 1}}"#)).unwrap_err();
            assert!(err.message.contains("must be true or false"), "{err}");
        }

        #[test]
        fn rejects_malformed_marks() {
            for (json, want) in [
                (r#"{"x-encore": true}"#, "must be an object"),
                (
                    r#"{"x-encore": {"sensitve": true}}"#,
                    "unknown \"x-encore\" key",
                ),
            ] {
                let err = sensitive(&obj(json)).unwrap_err();
                assert!(err.message.contains(want), "{json}: {err}");
            }
        }
    }
}
