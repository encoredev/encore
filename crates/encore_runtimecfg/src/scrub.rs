//! Typed paths into JSON documents.

pub use crate::pb::ScrubPath as Path;
pub use crate::pb::scrub_path::scrub_entry::Kind;
pub use crate::pb::scrub_path::{MapKey, MapValue, ObjectField, ScrubEntry};

/// An exact object member.
pub fn field(name: impl Into<String>) -> ScrubEntry {
    ScrubEntry {
        kind: Some(Kind::ObjectField(ObjectField {
            field_name: name.into(),
        })),
    }
}

/// A path of exact object members.
pub fn fields(names: &[&str]) -> Path {
    Path {
        entries: names.iter().map(|n| field(*n)).collect(),
    }
}

/// Every member name.
pub fn map_key() -> ScrubEntry {
    ScrubEntry {
        kind: Some(Kind::MapKey(MapKey {})),
    }
}

/// Every member value.
pub fn map_value() -> ScrubEntry {
    ScrubEntry {
        kind: Some(Kind::MapValue(MapValue {})),
    }
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("scrub path entry {entry}: {why}")]
pub struct Error {
    pub entry: usize,
    pub why: &'static str,
}

/// Each entry names a kind; map keys terminate a path.
pub fn validate(path: &Path) -> Result<(), Error> {
    for (entry, e) in path.entries.iter().enumerate() {
        let why = match &e.kind {
            None => "no kind",
            Some(Kind::MapKey(_)) if entry + 1 != path.entries.len() => "map_key must be last",
            _ => continue,
        };
        return Err(Error { entry, why });
    }
    Ok(())
}

/// The longest exact member name, in bytes.
pub fn longest_name(path: &Path) -> usize {
    path.entries
        .iter()
        .filter_map(|e| match &e.kind {
            Some(Kind::ObjectField(f)) => Some(f.field_name.len()),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_require_kinds_and_terminal_map_keys() {
        assert!(validate(&fields(&[])).is_ok());
        assert!(
            validate(&Path {
                entries: vec![field(""), map_value(), map_key()]
            })
            .is_ok()
        );
        assert_eq!(
            validate(&Path {
                entries: vec![ScrubEntry { kind: None }]
            })
            .unwrap_err()
            .why,
            "no kind"
        );
        assert_eq!(
            validate(&Path {
                entries: vec![map_key(), field("x")]
            })
            .unwrap_err()
            .why,
            "map_key must be last"
        );
    }
}
