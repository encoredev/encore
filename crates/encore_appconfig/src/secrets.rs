//! Fields that read a secret rather than hold a value.
//!
//! The type declares which secret a field reads (`#[config(secret =
//! "StripeKey")] api_key: Secret`); the schema marks the field with
//! `x-encore-secret`, and a value may not set it. So that the SDK can
//! deserialize the whole type in one go, the runtime puts a placeholder where
//! each such field goes — `{"$encore_secret": "<name>"}` — which the SDK's
//! secret types deserialize from. The name alone says which secret it is: a
//! secret's name has one scope across the app, and a process is given only
//! the secrets of the service it hosts, which the SDKs look up by name. The
//! secret's value itself never passes through config.

use serde_json::{Map, Value, json};

use crate::schema::SECRET_KEYWORD;

/// The key of the placeholder object a secret field deserializes from.
pub const PLACEHOLDER_KEY: &str = "$encore_secret";

/// One field of a schema that reads a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretField {
    /// The property names leading to the field, each with whether the value
    /// may leave it out because it is optional (`Option<T>`): the placeholder
    /// is not put where its parent is absent and optional.
    pub path: Vec<(String, bool)>,
    /// The secret's name. Its scope is the config's.
    pub name: String,
}

impl SecretField {
    /// Whether the field itself is optional (`Option<Secret>`): it is in the
    /// value only when its secret has a value, which is for the runtime to
    /// say — see [`insert_placeholders`].
    pub fn optional(&self) -> bool {
        self.path.last().is_some_and(|(_, optional)| *optional)
    }
}

/// Every secret field of `schema`, a JSON Schema as rendered by
/// [`crate::schema`]. Fields are reached through properties only: a secret
/// field inside an array or map would read one secret for every element, and
/// one inside a `oneOf` would be wherever the branch a value picks puts it,
/// so the parser refuses both. A recursive definition is looked into once
/// along each path, as [`crate::schema::Schema::holds_secret`] does, so the
/// walk ends: a secret field in one would be at every depth of a value, and
/// the parser refuses that too (see
/// [`crate::schema::Document::recursive_secret`]).
///
/// The fields are in path order, whichever order the schema's JSON object
/// keeps its properties in (serde_json's `preserve_order` decides that, and
/// any crate in a build may turn it on).
pub fn secret_fields(schema: &Value) -> Vec<SecretField> {
    let mut out = Vec::new();
    walk(
        schema,
        schema,
        &mut Vec::new(),
        &mut Vec::new(),
        &mut out,
        0,
    );
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn walk<'a>(
    root: &'a Value,
    schema: &'a Value,
    path: &mut Vec<(String, bool)>,
    // The definitions the walk is inside of, along `path`.
    active: &mut Vec<&'a str>,
    out: &mut Vec<SecretField>,
    depth: u32,
) {
    if depth > 64 {
        return;
    }
    let Some(obj) = schema.as_object() else {
        return;
    };
    if let Some(secret) = obj.get(SECRET_KEYWORD) {
        if let Some(name) = secret.as_str() {
            out.push(SecretField {
                path: path.clone(),
                name: name.to_string(),
            });
        }
        return;
    }
    if let Some(reference) = obj.get("$ref").and_then(Value::as_str) {
        let target = reference.strip_prefix('#').and_then(|p| root.pointer(p));
        if let Some(target) = target.filter(|_| !active.contains(&reference)) {
            active.push(reference);
            walk(root, target, path, active, out, depth + 1);
            active.pop();
        }
    }
    // `T | null`: an optional value of `T`.
    if let Some(Value::Array(branches)) = obj.get("anyOf") {
        for branch in branches
            .iter()
            .filter(|b| b.get("type") != Some(&json!("null")))
        {
            let before = out.len();
            walk(root, branch, path, active, out, depth + 1);
            // The property holding an optional value may be left out.
            if let Some(i) = path.len().checked_sub(1) {
                for field in &mut out[before..] {
                    field.path[i].1 = true;
                }
            }
        }
    }
    if let Some(Value::Object(properties)) = obj.get("properties") {
        for (name, prop) in properties {
            path.push((name.clone(), false));
            walk(root, prop, path, active, out, depth + 1);
            path.pop();
        }
    }
}

/// The placeholder a secret field deserializes from: the secret's name.
pub fn placeholder(name: &str) -> Value {
    json!({ PLACEHOLDER_KEY: name })
}

/// Puts a placeholder into `value` for each of `fields`. A field whose optional
/// parent the value leaves out is left out too; a required parent that is
/// missing is made, holding just the placeholder. An [optional] field the
/// value sets to `null` stays `null`; one whose secret has no value the
/// caller leaves out of `fields`, so that it reads as absent rather than as a
/// secret that can't be read.
///
/// [optional]: SecretField::optional
pub fn insert_placeholders(value: &mut Value, fields: &[SecretField]) {
    'fields: for field in fields {
        let Some(((last, _), parents)) = field.path.split_last() else {
            continue;
        };
        let mut node = &mut *value;
        for (name, optional) in parents {
            let Value::Object(obj) = node else {
                continue 'fields;
            };
            if !obj.contains_key(name) {
                if *optional {
                    continue 'fields;
                }
                obj.insert(name.clone(), Value::Object(Map::new()));
            }
            node = obj.get_mut(name).expect("inserted above");
        }
        if let Value::Object(obj) = node {
            if field.optional() && obj.get(last).is_some_and(Value::is_null) {
                continue;
            }
            obj.insert(last.clone(), placeholder(&field.name));
        }
    }
}

/// What a config's sources show in place of a value a file writes into a
/// secret field.
pub const REDACTED: &str = "<redacted>";

/// `value` with what it has in each of `fields` redacted. Config never sets
/// a secret field, and a file that does is reported, but what it wrote there
/// may be the secret itself. A `null`, which in a layer deletes, is kept.
pub fn redacted(value: &Value, fields: &[SecretField]) -> Value {
    let mut value = value.clone();
    for field in fields {
        let at = field
            .path
            .iter()
            .try_fold(&mut value, |at, (name, _)| at.get_mut(name.as_str()));
        if let Some(at) = at.filter(|at| !at.is_null()) {
            *at = Value::String(REDACTED.to_string());
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::{Document, Property, Schema};

    fn schema() -> Value {
        let secret = |name: &str| Schema::Secret {
            name: name.into(),
            optional: false,
        };
        Document {
            root: Schema::Object(vec![
                Property::new("stripe", Schema::Ref("Stripe".into()), true),
                Property::new(
                    "fallback",
                    Schema::Nullable(Box::new(Schema::Ref("Stripe".into()))),
                    false,
                ),
            ]),
            defs: [(
                "Stripe".to_string(),
                Schema::Object(vec![
                    Property::new("endpoint", Schema::string(), true),
                    Property::new("api_key", secret("StripeKey"), false),
                ]),
            )]
            .into(),
            description: None,
        }
        .to_json()
    }

    #[test]
    fn fields_are_found_through_refs_and_optionals() {
        let fields = secret_fields(&schema());
        assert_eq!(
            fields,
            vec![
                SecretField {
                    path: vec![("fallback".into(), true), ("api_key".into(), false)],
                    name: "StripeKey".into(),
                },
                SecretField {
                    path: vec![("stripe".into(), false), ("api_key".into(), false)],
                    name: "StripeKey".into(),
                },
            ]
        );
    }

    #[test]
    fn a_recursive_definition_is_looked_into_once_along_a_path() {
        // Two references back to itself: followed to the depth limit, the
        // paths would double at each level.
        let node = || Schema::Nullable(Box::new(Schema::Ref("Node".into())));
        let schema = Document {
            root: Schema::Ref("Node".into()),
            defs: [(
                "Node".to_string(),
                Schema::Object(vec![
                    Property::new("left", node(), false),
                    Property::new("right", node(), false),
                    Property::new(
                        "key",
                        Schema::Secret {
                            name: "Key".into(),
                            optional: false,
                        },
                        false,
                    ),
                ]),
            )]
            .into(),
            description: None,
        }
        .to_json();
        let fields = secret_fields(&schema);
        assert_eq!(
            fields,
            vec![SecretField {
                path: vec![("key".into(), false)],
                name: "Key".into(),
            }]
        );
    }

    #[test]
    fn placeholders_go_where_the_value_has_room_for_them() {
        let fields = secret_fields(&schema());
        let mut value = json!({"stripe": {"endpoint": "https://api.stripe.com"}});
        insert_placeholders(&mut value, &fields);
        assert_eq!(
            value,
            json!({"stripe": {
                "endpoint": "https://api.stripe.com",
                "api_key": {"$encore_secret": "StripeKey"},
            }})
        );

        let mut value = json!({"stripe": {"endpoint": "a"}, "fallback": {"endpoint": "b"}});
        insert_placeholders(&mut value, &fields);
        assert!(value.pointer("/fallback/api_key/$encore_secret").is_some());
    }

    #[test]
    fn an_optional_secret_field_the_value_sets_to_null_stays_null() {
        let schema = Document {
            root: Schema::Object(vec![Property::new(
                "webhook",
                Schema::Nullable(Box::new(Schema::Secret {
                    name: "Webhook".into(),
                    optional: false,
                })),
                false,
            )]),
            defs: Default::default(),
            description: None,
        }
        .to_json();
        let fields = secret_fields(&schema);
        assert_eq!(fields.len(), 1);
        assert!(fields[0].optional());

        let mut value = json!({"webhook": null});
        insert_placeholders(&mut value, &fields);
        assert_eq!(value, json!({"webhook": null}));

        let mut value = json!({});
        insert_placeholders(&mut value, &fields);
        assert!(value.pointer("/webhook/$encore_secret").is_some());
    }

    #[test]
    fn what_a_value_has_in_a_secret_field_is_redacted() {
        let schema = json!({
            "type": "object",
            "properties": {
                "max_items": {"type": "integer"},
                "api_key": {"x-encore-secret": "K"},
                "stripe": {
                    "type": "object",
                    "properties": {
                        "key": {"x-encore-secret": "S"},
                    },
                },
            },
        });
        let fields = secret_fields(&schema);
        assert_eq!(
            redacted(
                &json!({"max_items": 1, "api_key": "sk_live", "stripe": {"key": {"a": 1}}}),
                &fields
            ),
            json!({"max_items": 1, "api_key": "<redacted>", "stripe": {"key": "<redacted>"}})
        );
        // What it leaves out or deletes stays so.
        assert_eq!(
            redacted(&json!({"api_key": null, "stripe": 1}), &fields),
            json!({"api_key": null, "stripe": 1})
        );
    }
}
