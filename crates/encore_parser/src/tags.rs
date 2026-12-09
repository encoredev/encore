//! Tags: the key/value classification a domain, a service, a frontend, a
//! gateway or a resource declares (`{ "data": "pci", "tier": "core" }`), for
//! policies to read.
//!
//! Every SDK and config file reads tags as written; the rules are checked
//! here, once, so that they are the same in every language. They are those of
//! a Google Cloud label, the strictest of the clouds Encore deploys to, so a
//! tag can be put on the cloud resource it classifies.

use serde::de::{Deserialize, Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::Value;

use crate::ir::Tags;
use crate::service::{ConfigError, value_range};

/// The most tags one domain, service or resource may have. Clouds allow 50
/// (AWS) or 64 (GCP) on a resource, and Encore puts some of its own there.
pub const MAX_TAGS: usize = 32;

/// The longest a tag's key or value may be.
pub const MAX_TAG_LEN: usize = 63;

/// The prefix of the keys Encore keeps for tags of its own.
pub const RESERVED_PREFIX: &str = "encore";

/// Checks `tags` follow the rules: at most [`MAX_TAGS`] of them, each key
/// lowercase letters, digits, `_` and `-`, starting with a letter and not
/// with [`RESERVED_PREFIX`], each value the same characters or empty, both at
/// most [`MAX_TAG_LEN`] characters. The first problem's message if not.
pub fn check(tags: &Tags) -> Result<(), String> {
    if tags.len() > MAX_TAGS {
        return Err(format!(
            "{} tags is too many: at most {MAX_TAGS} are allowed",
            tags.len()
        ));
    }
    for (key, value) in tags {
        check_key(key)?;
        check_value(key, value)?;
    }
    Ok(())
}

/// The `tags` of a config file (`encore.service.json`, `encore.frontend.json`,
/// `encore.gateway.json`, `encore.domain.json`), whose `text` is the file's:
/// an object of strings, each key once, checked. Empty when the file has
/// none. An error points at the value.
pub(crate) fn from_config(text: &str, raw: Option<Value>) -> Result<Tags, ConfigError> {
    let range = value_range(text, "tags");
    let err = |message: String| ConfigError { message, at: range };
    let Some(raw) = raw else {
        return Ok(Tags::new());
    };
    let Value::Object(object) = raw else {
        return Err(err(
            "\"tags\" must be an object of strings, like {\"data\": \"pci\"}".to_string(),
        ));
    };
    // `raw` kept only the last of a key written twice, so the duplicate is
    // looked for in the text itself.
    if let Some((start, end)) = range {
        let written = &text[start as usize..end as usize];
        if let Ok(FirstRepeatedKey(Some(key))) = serde_json::from_str(written) {
            return Err(err(format!("tag {key:?} is written twice")));
        }
    }
    let mut tags = Tags::new();
    for (key, value) in object {
        let Value::String(value) = value else {
            return Err(err(format!("the value of tag {key:?} must be a string")));
        };
        tags.insert(key, value);
    }
    check(&tags).map_err(err)?;
    Ok(tags)
}

/// The first key a JSON object writes a second time, if any. `serde_json`
/// keeps only the last value of a repeated key, so a [`Value`] cannot tell.
struct FirstRepeatedKey(Option<String>);

impl<'de> Deserialize<'de> for FirstRepeatedKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Keys;
        impl<'de> Visitor<'de> for Keys {
            type Value = FirstRepeatedKey;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut seen = std::collections::BTreeSet::new();
                let mut repeated = None;
                while let Some(key) = map.next_key::<String>()? {
                    map.next_value::<IgnoredAny>()?;
                    if repeated.is_none() && !seen.insert(key.clone()) {
                        repeated = Some(key);
                    }
                }
                Ok(FirstRepeatedKey(repeated))
            }
        }
        deserializer.deserialize_map(Keys)
    }
}

fn check_key(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("a tag key must not be empty".to_string());
    }
    if key.len() > MAX_TAG_LEN {
        return Err(format!(
            "tag key {key:?} is longer than {MAX_TAG_LEN} characters"
        ));
    }
    if !key.starts_with(|c: char| c.is_ascii_lowercase()) || !key.chars().all(allowed) {
        return Err(format!(
            "invalid tag key {key:?}: must be lowercase letters, digits, `_` and `-`, \
             starting with a letter"
        ));
    }
    if key.starts_with(RESERVED_PREFIX) {
        return Err(format!(
            "invalid tag key {key:?}: keys starting with {RESERVED_PREFIX:?} are reserved \
             for Encore's own tags"
        ));
    }
    Ok(())
}

fn check_value(key: &str, value: &str) -> Result<(), String> {
    if value.len() > MAX_TAG_LEN {
        return Err(format!(
            "the value of tag {key:?} is longer than {MAX_TAG_LEN} characters"
        ));
    }
    if !value.chars().all(allowed) {
        return Err(format!(
            "invalid value {value:?} of tag {key:?}: must be lowercase letters, digits, \
             `_` and `-`, or empty"
        ));
    }
    Ok(())
}

fn allowed(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-'
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(pairs: &[(&str, &str)]) -> Tags {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn accepts_lowercase_keys_and_values() {
        assert!(check(&tags(&[("data", "pci"), ("tier", "core-1"), ("flag", "")])).is_ok());
        assert!(check(&Tags::new()).is_ok());
    }

    #[test]
    fn rejects_what_a_cloud_label_cannot_be() {
        for (key, value) in [
            ("", "x"),
            ("Data", "pci"),
            ("1st", "x"),
            ("data.class", "x"),
            ("team/owner", "x"),
            ("data", "PCI"),
            ("data", "a b"),
        ] {
            assert!(check(&tags(&[(key, value)])).is_err(), "{key:?}={value:?}");
        }
        let long = "a".repeat(MAX_TAG_LEN + 1);
        assert!(check(&tags(&[(&long, "")])).is_err());
        assert!(check(&tags(&[("data", &long)])).is_err());
    }

    #[test]
    fn reserves_encore_keys() {
        let err = check(&tags(&[("encore-shared", "read")])).unwrap_err();
        assert!(err.contains("reserved"), "{err}");
    }

    #[test]
    fn a_config_s_tags_write_each_key_once() {
        let text = r#"{ "tags": { "data": "pci", "tier": "core", "data": "public" } }"#;
        let raw: serde_json::Map<String, Value> = serde_json::from_str(text).unwrap();
        let err = from_config(text, raw.get("tags").cloned()).unwrap_err();
        assert_eq!(err.message, "tag \"data\" is written twice");
        assert_eq!(err.at, value_range(text, "tags"));

        let text = r#"{ "tags": { "data": "pci", "tier": "core" } }"#;
        let raw: serde_json::Map<String, Value> = serde_json::from_str(text).unwrap();
        let Ok(tags) = from_config(text, raw.get("tags").cloned()) else {
            panic!("tags written once are read");
        };
        assert_eq!(tags.len(), 2);
    }

    #[test]
    fn limits_the_count() {
        let many: Tags = (0..=MAX_TAGS)
            .map(|i| (format!("k{i}"), String::new()))
            .collect();
        assert!(check(&many).unwrap_err().contains("too many"));
    }
}
