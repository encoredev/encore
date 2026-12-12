//! A config's schema as an editor should check a config file against it.
//!
//! The schema the metadata carries describes a config's whole value, with
//! Encore's own keywords. An editor sees one file at a time, and most files
//! are overlays — partial values — so what it is given differs:
//!
//! - For a file ([`for_file`]), no field is required: an overlay may leave any
//!   out, and even the base file may leave one to the overlays. Whether the
//!   merged value is complete is for `encore config validate` and the daemon
//!   to say.
//! - A field that reads a secret may not be written at all, which a plain
//!   validator learns from `"not": {}`.
//! - The top-level `$schema` key a JSON file names its schema with is allowed.
//!
//! [`for_value`] keeps the required fields, for checking a whole value.

use serde_json::{Map, Value, json};

use crate::schema::SECRET_KEYWORD;

/// The key a JSON file names its schema with, which is not part of
/// the config's value.
pub const SCHEMA_KEY: &str = "$schema";

/// `schema`, for checking one config file: any layer of the value.
pub fn for_file(schema: &Value) -> Value {
    let mut out = root(schema);
    strip_required(&mut out);
    secrets(&mut out);
    out
}

/// `schema`, for checking a config's whole value.
pub fn for_value(schema: &Value) -> Value {
    let mut out = root(schema);
    secrets(&mut out);
    out
}

/// `schema` with its root written out (rather than a `$ref`, which a sibling
/// property could not be added to) and `$schema` allowed in it.
fn root(schema: &Value) -> Value {
    let mut out = schema.clone();
    let target = schema
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(|r| r.strip_prefix('#'))
        .and_then(|p| schema.pointer(p))
        .cloned();
    if let (Some(Value::Object(target)), Value::Object(out)) = (target, &mut out) {
        out.remove("$ref");
        for (k, v) in target {
            out.entry(k).or_insert(v);
        }
    }
    // Any object root, a map's too: its `additionalProperties` would
    // otherwise check `$schema` as one of its entries. An array or scalar
    // root has no key to name a schema with.
    if let Value::Object(out) = &mut out
        && out.get("type").and_then(Value::as_str) == Some("object")
        && let Value::Object(properties) = out.entry("properties").or_insert_with(|| json!({}))
    {
        properties.insert(
                    SCHEMA_KEY.to_string(),
                    json!({ "type": "string", "description": "The schema an editor checks this file against." }),
                );
    }
    out
}

fn strip_required(node: &mut Value) {
    match node {
        Value::Object(map) => {
            map.remove("required");
            map.values_mut().for_each(strip_required);
        }
        Value::Array(items) => items.iter_mut().for_each(strip_required),
        _ => {}
    }
}

/// Makes every secret field one no value satisfies.
fn secrets(node: &mut Value) {
    match node {
        Value::Object(map) => {
            if let Some(secret) = map.get(SECRET_KEYWORD).cloned() {
                let name = secret.get("name").and_then(Value::as_str).unwrap_or("?");
                let mut replaced = Map::new();
                replaced.insert("not".into(), json!({}));
                replaced.insert(
                    "description".into(),
                    json!(format!(
                        "Read from the secret {name}: config doesn't set it. Give the secret a \
                         value with `encore secret set {name}`."
                    )),
                );
                replaced.insert(SECRET_KEYWORD.into(), secret);
                *map = replaced;
                return;
            }
            map.values_mut().for_each(secrets);
        }
        Value::Array(items) => items.iter_mut().for_each(secrets),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Document, Property, Schema};
    use crate::validate::{Mode, validate};

    fn schema() -> Value {
        Document {
            root: Schema::Ref("Checkout".into()),
            defs: [(
                "Checkout".to_string(),
                Schema::Object(vec![
                    Property::new("max_items", Schema::integer(), true),
                    Property::new(
                        "api_key",
                        Schema::Secret {
                            name: "StripeKey".into(),
                            optional: false,
                        },
                        false,
                    ),
                    Property::new(
                        "rules",
                        Schema::array(Schema::Object(vec![Property::new(
                            "id",
                            Schema::string(),
                            true,
                        )])),
                        false,
                    ),
                ]),
            )]
            .into(),
            description: None,
        }
        .to_json()
    }

    #[test]
    fn a_file_may_leave_fields_out_and_name_its_schema() {
        let file = for_file(&schema());
        let value = json!({ "$schema": "http://localhost:9400/x.json" });
        assert_eq!(validate(&file, &value, Mode::Full), vec![]);
        assert_eq!(
            validate(&file, &json!({ "rules": [{}] }), Mode::Full),
            vec![]
        );
        assert_eq!(
            validate(&file, &json!({ "max_item": 1 }), Mode::Full).len(),
            1
        );
    }

    #[test]
    fn a_map_file_may_name_its_schema() {
        let map = Document {
            root: Schema::Map {
                values: Box::new(Schema::integer()),
            },
            defs: Default::default(),
            description: None,
        }
        .to_json();
        let file = for_file(&map);
        let value = json!({ "$schema": "http://localhost:9400/x.json", "eu": 3 });
        assert_eq!(validate(&file, &value, Mode::Full), vec![]);
        assert_eq!(
            validate(&file, &json!({ "eu": "three" }), Mode::Full).len(),
            1
        );
        // An array has no key for it.
        let list = Document {
            root: Schema::array(Schema::integer()),
            defs: Default::default(),
            description: None,
        }
        .to_json();
        assert!(for_file(&list).get("properties").is_none());
    }

    #[test]
    fn a_whole_value_keeps_its_required_fields() {
        let whole = for_value(&schema());
        assert_eq!(validate(&whole, &json!({}), Mode::Full).len(), 1);
        assert_eq!(
            validate(&whole, &json!({ "max_items": 1 }), Mode::Full),
            vec![]
        );
    }

    #[test]
    fn a_secret_field_is_never_valid() {
        let file = for_file(&schema());
        assert_eq!(file["properties"]["api_key"]["not"], json!({}));
        // A plain validator, which knows nothing of x-encore-secret, refuses
        // it: so does this one, for its own reason.
        assert_eq!(
            validate(&file, &json!({ "api_key": "sk" }), Mode::Full).len(),
            1
        );
    }
}
