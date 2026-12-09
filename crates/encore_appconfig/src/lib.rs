//! Application config: typed values a service declares in code and reads at
//! runtime, with their values written in TOML or JSON.
//!
//! The pieces, in the order a value meets them:
//!
//! - [`schema`]: the schema of a config's value. The parser derives it from the
//!   declared type and renders it as JSON Schema (2020-12); the metadata and
//!   the runtime config carry that JSON text.
//! - [`files`] (feature `files`): where values are written — a
//!   `<name>.config.toml` (or `.json`) per config, beside `encore.app.json`
//!   or the declaring `encore.service.json`, with overlays per environment
//!   type and name — and how they are layered into one value per config.
//! - [`merge`]: how layers combine: JSON Merge Patch (RFC 7396).
//! - [`validate`]: whether a value satisfies its schema, with every reason it
//!   does not, each at a JSON pointer.
//! - [`secrets`]: fields that read a secret rather than hold a value. The
//!   value never contains them; the runtime puts a placeholder where each one
//!   goes before the SDK deserializes it.
//! - [`live`]: the file a running process watches for new values.
//! - [`ide`]: a config's schema as an editor checks one of its files against
//!   it; `files::link` names it in a file.
//!
//! Only the subset of JSON Schema the parser emits is understood (see
//! [`validate`]): enough to describe what serde, Go's `encoding/json` and the
//! other SDKs' decoders accept, and nothing a schema from elsewhere would need.

pub mod ide;
pub mod live;
pub mod merge;
pub mod pointer;
pub mod schema;
pub mod secrets;
pub mod validate;

#[cfg(feature = "files")]
pub mod files;

pub use validate::{Mode, ValidationError, validate};

/// Whether `name` is a usable config name: an identifier — a letter or
/// underscore, then letters, digits and underscores. The same rule secret
/// names follow, so a name is a valid key in every file format without
/// quoting.
pub fn is_config_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let letter = |c: char| c == '_' || c.is_alphabetic();
    letter(first) && chars.all(|c| letter(c) || c.is_numeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_names_are_identifiers() {
        assert!(is_config_name("checkout"));
        assert!(is_config_name("_private2"));
        assert!(is_config_name("Flags"));
        assert!(!is_config_name(""));
        assert!(!is_config_name("2fa"));
        assert!(!is_config_name("feature-flags"));
        assert!(!is_config_name("a.b"));
    }
}
