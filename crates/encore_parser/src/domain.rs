//! Domain-configuration frontend: turns the contents of an
//! `encore.domain.json` file into the language-agnostic [`crate::ir::Domain`].
//!
//! The smallest of the config files: a domain declares no code and runs
//! nothing, so it is a name, a description and tags. Unknown keys are
//! rejected, as `encore.gateway.json`'s are: with so few keys a typo is far
//! likelier than a key from a newer Encore.

use serde::Deserialize;
use serde_json::Value;

use crate::ir::Domain;
use crate::service::{ConfigError, check_name};

/// The on-disk shape of an `encore.domain.json` file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    name: Option<String>,
    /// The JSON schema an editor checks the file against, named by URL.
    /// Encore ignores it.
    #[serde(default, rename = "$schema")]
    #[allow(dead_code)]
    schema: Option<serde::de::IgnoredAny>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    tags: Option<Value>,
    /// The domain's policies: read and checked by
    /// [`crate::queries::policy_declarations`], which reports their
    /// problems one by one rather than failing the domain.
    #[serde(default)]
    #[allow(dead_code)]
    policies: Option<Value>,
}

/// Parse the contents of an `encore.domain.json` file at `file_path` into a
/// [`Domain`], returning a human-readable message describing the first problem
/// found. `file_path`'s parent directory becomes the domain's
/// [`root_dir`](Domain::root_dir). Its id is its name, and it has no parent,
/// until metadata assembly places it among the app's other domains.
pub fn parse_config(text: &str, file_path: &str) -> Result<Domain, String> {
    parse_config_at(text, file_path).map_err(|e| e.message)
}

/// [`parse_config`], with the position of a problem that is about one value.
pub(crate) fn parse_config_at(text: &str, file_path: &str) -> Result<Domain, ConfigError> {
    let raw: RawConfig =
        serde_json::from_str(text).map_err(|e| format!("invalid encore.domain.json: {e}"))?;
    let name = check_name(text, "encore.domain.json", "domain", raw.name)?;
    let tags = crate::tags::from_config(text, raw.tags)?;
    Ok(Domain {
        id: name.clone(),
        name,
        parent: None,
        doc: raw
            .description
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty()),
        tags,
        root_dir: std::path::Path::new(file_path)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_name_description_and_tags() {
        let d = parse_config(
            r#"{"name": "billing", "description": " Money in. ", "tags": {"data": "pci"}}"#,
            "/app/billing/encore.domain.json",
        )
        .unwrap();
        assert_eq!(d.name, "billing");
        assert_eq!(d.id, "billing");
        assert_eq!(d.doc.as_deref(), Some("Money in."));
        assert_eq!(d.tags.get("data").map(String::as_str), Some("pci"));
        assert_eq!(d.root_dir, "/app/billing");
    }

    #[test]
    fn rejects_unknown_keys_bad_names_and_bad_tags() {
        let path = "/app/billing/encore.domain.json";
        assert!(parse_config(r#"{"name": "billing", "exports": []}"#, path).is_err());
        assert!(parse_config(r#"{"name": "Billing"}"#, path).is_err());
        assert!(parse_config(r#"{}"#, path).is_err());
        let err =
            parse_config_at(r#"{"name": "billing", "tags": {"Data": "pci"}}"#, path).unwrap_err();
        assert!(err.message.contains("tag key"), "{}", err.message);
        assert!(err.at.is_some());
        assert!(parse_config(r#"{"name": "billing", "tags": {"data": 1}}"#, path).is_err());
    }

    #[test]
    fn takes_a_json_schema_reference() {
        let d = parse_config(
            r#"{"$schema": "./domain.schema.json", "name": "billing"}"#,
            "/app/billing/encore.domain.json",
        )
        .unwrap();
        assert_eq!(d.name, "billing");
    }
}
