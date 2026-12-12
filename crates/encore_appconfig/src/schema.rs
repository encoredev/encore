//! The schema of a config's value, as the parser derives it from the declared
//! type, and its rendering as JSON Schema (2020-12).
//!
//! [`Schema`] is deliberately small: it is what the languages' decoders accept
//! (serde, Go's `encoding/json`, …) that a schema can state honestly, and a
//! frontend refuses a type it cannot describe with it rather than describe it
//! approximately. Everything downstream — the metadata, the runtime, Encore
//! Cloud — sees only the rendered JSON Schema.
//!
//! Encore's extensions to JSON Schema are keywords prefixed `x-encore-`:
//!
//! - `x-encore-secret: "<name>"` marks a field that reads the secret `<name>`.
//!   A value may not set it; see [`crate::secrets`]. The secret has the
//!   config's own scope, and a name has one scope across the app, so the name
//!   alone says which secret it is.
//! - `x-encore-format: "duration"` marks a string holding a duration, such as
//!   `"1h30m"` or `"250ms"`. It comes with a `pattern` saying the same, so a
//!   validator that ignores the keyword still checks it. Encore's validator also
//!   refuses one longer than every SDK can hold.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// The JSON Schema dialect a rendered schema declares.
pub const DIALECT: &str = "https://json-schema.org/draft/2020-12/schema";

/// The keyword marking a field that reads a secret.
pub const SECRET_KEYWORD: &str = "x-encore-secret";

/// The keyword marking a secret field as optional (`OptionalSecret`).
pub const SECRET_OPTIONAL_KEYWORD: &str = "x-encore-secret-optional";

/// The keyword naming a string's format, where JSON Schema has none for it.
pub const FORMAT_KEYWORD: &str = "x-encore-format";

/// What a duration string looks like: one or more numbers, each with a unit —
/// Go's `time.ParseDuration` syntax, without a sign.
pub const DURATION_PATTERN: &str = r"^([0-9]+(\.[0-9]+)?(ns|us|µs|ms|s|m|h))+$";

/// A string format JSON Schema itself names, or Encore's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringFormat {
    /// A duration (`"30s"`); rendered with [`FORMAT_KEYWORD`] and a pattern.
    Duration,
}

/// The schema of a value.
#[derive(Debug, Clone, PartialEq)]
pub enum Schema {
    /// Any JSON value.
    Any,
    Bool,
    /// An integer, within the bounds given. `i128` holds both the `u64` and the
    /// `i64` range, which is what a decoder may accept.
    Integer {
        min: Option<i128>,
        max: Option<i128>,
    },
    /// Any number.
    Number {
        min: Option<f64>,
        max: Option<f64>,
    },
    String {
        min_len: Option<u64>,
        max_len: Option<u64>,
        pattern: Option<String>,
        format: Option<StringFormat>,
    },
    /// Exactly this value.
    Const(Value),
    /// One of these values.
    Enum(Vec<Value>),
    Array {
        items: Box<Schema>,
        min_items: Option<u64>,
        max_items: Option<u64>,
        unique: bool,
    },
    /// An object of any keys, each holding a value of `values`.
    Map {
        values: Box<Schema>,
    },
    /// An object of exactly these properties.
    Object(Vec<Property>),
    /// The schema, or `null`.
    Nullable(Box<Schema>),
    /// Exactly one of these: an enum with data, each variant a branch.
    OneOf(Vec<Schema>),
    /// A named definition of the [`Document`].
    Ref(String),
    /// A field that reads the secret `name`, of the config's own scope:
    /// never part of the value.
    Secret {
        name: String,
        optional: bool,
    },
}

/// One property of an [`Schema::Object`].
#[derive(Debug, Clone, PartialEq)]
pub struct Property {
    pub name: String,
    pub schema: Schema,
    /// Whether a value must have it. A property with a default in code, or of
    /// an optional type, is not.
    pub required: bool,
    pub description: Option<String>,
}

impl Property {
    pub fn new(name: impl Into<String>, schema: Schema, required: bool) -> Self {
        Property {
            name: name.into(),
            schema,
            required,
            description: None,
        }
    }

    pub fn description(mut self, description: Option<String>) -> Self {
        self.description = description;
        self
    }
}

impl Schema {
    /// An integer with no bounds of its own.
    pub fn integer() -> Self {
        Schema::Integer {
            min: None,
            max: None,
        }
    }

    pub fn number() -> Self {
        Schema::Number {
            min: None,
            max: None,
        }
    }

    pub fn string() -> Self {
        Schema::String {
            min_len: None,
            max_len: None,
            pattern: None,
            format: None,
        }
    }

    pub fn array(items: Schema) -> Self {
        Schema::Array {
            items: Box::new(items),
            min_items: None,
            max_items: None,
            unique: false,
        }
    }

    /// Whether a secret field is anywhere in the schema, looking through
    /// references to `defs`. The runtime puts a secret's placeholder by its
    /// field's path through properties alone (see [`crate::secrets`]), so a
    /// frontend refuses a list, map or `oneOf` that holds one.
    pub fn holds_secret(&self, defs: &BTreeMap<String, Schema>) -> bool {
        fn holds<'a>(
            s: &'a Schema,
            defs: &'a BTreeMap<String, Schema>,
            seen: &mut Vec<&'a str>,
        ) -> bool {
            match s {
                Schema::Secret { .. } => true,
                Schema::Array { items, .. } => holds(items, defs, seen),
                Schema::Map { values } => holds(values, defs, seen),
                Schema::Nullable(inner) => holds(inner, defs, seen),
                Schema::Object(props) => props.iter().any(|p| holds(&p.schema, defs, seen)),
                Schema::OneOf(branches) => branches.iter().any(|b| holds(b, defs, seen)),
                Schema::Ref(name) => {
                    // A recursive definition is looked into once.
                    if seen.contains(&name.as_str()) {
                        return false;
                    }
                    seen.push(name);
                    defs.get(name).is_some_and(|d| holds(d, defs, seen))
                }
                Schema::Any
                | Schema::Bool
                | Schema::Integer { .. }
                | Schema::Number { .. }
                | Schema::String { .. }
                | Schema::Const(_)
                | Schema::Enum(_) => false,
            }
        }
        holds(self, defs, &mut Vec::new())
    }

    /// The definitions the schema refers to itself, without looking into
    /// them, in the order it names them.
    fn refs<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Schema::Ref(name) => out.push(name),
            Schema::Array { items, .. } => items.refs(out),
            Schema::Map { values } => values.refs(out),
            Schema::Nullable(inner) => inner.refs(out),
            Schema::Object(props) => props.iter().for_each(|p| p.schema.refs(out)),
            Schema::OneOf(branches) => branches.iter().for_each(|b| b.refs(out)),
            Schema::Any
            | Schema::Bool
            | Schema::Integer { .. }
            | Schema::Number { .. }
            | Schema::String { .. }
            | Schema::Const(_)
            | Schema::Enum(_)
            | Schema::Secret { .. } => {}
        }
    }

    /// Renders the schema as a JSON Schema subschema.
    pub fn to_json(&self) -> Value {
        match self {
            Schema::Any => json!({}),
            Schema::Bool => json!({"type": "boolean"}),
            Schema::Integer { min, max } => {
                let mut m = typed("integer");
                if let Some(min) = min {
                    m.insert("minimum".into(), int_value(*min));
                }
                if let Some(max) = max {
                    m.insert("maximum".into(), int_value(*max));
                }
                Value::Object(m)
            }
            Schema::Number { min, max } => {
                let mut m = typed("number");
                if let Some(min) = min {
                    m.insert("minimum".into(), json!(min));
                }
                if let Some(max) = max {
                    m.insert("maximum".into(), json!(max));
                }
                Value::Object(m)
            }
            Schema::String {
                min_len,
                max_len,
                pattern,
                format,
            } => {
                let mut m = typed("string");
                if let Some(n) = min_len {
                    m.insert("minLength".into(), json!(n));
                }
                if let Some(n) = max_len {
                    m.insert("maxLength".into(), json!(n));
                }
                match (pattern, format) {
                    (_, Some(StringFormat::Duration)) => {
                        m.insert(FORMAT_KEYWORD.into(), json!("duration"));
                        m.insert("pattern".into(), json!(DURATION_PATTERN));
                    }
                    (Some(p), None) => {
                        m.insert("pattern".into(), json!(p));
                    }
                    (None, None) => {}
                }
                Value::Object(m)
            }
            Schema::Const(v) => json!({"const": v}),
            Schema::Enum(values) => json!({"enum": values}),
            Schema::Array {
                items,
                min_items,
                max_items,
                unique,
            } => {
                let mut m = typed("array");
                m.insert("items".into(), items.to_json());
                if let Some(n) = min_items {
                    m.insert("minItems".into(), json!(n));
                }
                if let Some(n) = max_items {
                    m.insert("maxItems".into(), json!(n));
                }
                if *unique {
                    m.insert("uniqueItems".into(), json!(true));
                }
                Value::Object(m)
            }
            Schema::Map { values } => {
                let mut m = typed("object");
                m.insert("additionalProperties".into(), values.to_json());
                Value::Object(m)
            }
            Schema::Object(props) => {
                let mut m = typed("object");
                let mut properties = Map::new();
                let mut required = Vec::new();
                for p in props {
                    let mut schema = p.schema.to_json();
                    if let (Some(desc), Value::Object(obj)) = (&p.description, &mut schema) {
                        obj.insert("description".into(), json!(desc));
                    }
                    properties.insert(p.name.clone(), schema);
                    if p.required {
                        required.push(json!(p.name));
                    }
                }
                m.insert("properties".into(), Value::Object(properties));
                if !required.is_empty() {
                    m.insert("required".into(), Value::Array(required));
                }
                m.insert("additionalProperties".into(), json!(false));
                Value::Object(m)
            }
            Schema::Nullable(inner) => json!({"anyOf": [inner.to_json(), {"type": "null"}]}),
            Schema::OneOf(branches) => {
                json!({"oneOf": branches.iter().map(Schema::to_json).collect::<Vec<_>>()})
            }
            Schema::Ref(name) => json!({"$ref": format!("#/$defs/{name}")}),
            Schema::Secret { name, optional } => {
                let mut m = Map::new();
                m.insert(SECRET_KEYWORD.into(), json!(name));
                if *optional {
                    m.insert(SECRET_OPTIONAL_KEYWORD.into(), json!(true));
                }
                m.insert(
                    "description".into(),
                    json!(format!("Read from the secret {name}.")),
                );
                Value::Object(m)
            }
        }
    }
}

fn typed(ty: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("type".into(), json!(ty));
    m
}

fn int_value(n: i128) -> Value {
    if let Ok(n) = i64::try_from(n) {
        json!(n)
    } else if let Ok(n) = u64::try_from(n) {
        json!(n)
    } else {
        // Beyond what JSON numbers carry exactly; a bound this wide bounds
        // nothing a decoder would accept anyway.
        json!(n as f64)
    }
}

/// A config's whole schema: the root, the named definitions it refers to, and
/// the description from the declaration's doc comment.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    pub root: Schema,
    pub defs: BTreeMap<String, Schema>,
    pub description: Option<String>,
}

impl Document {
    /// Renders the document as a JSON Schema.
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("$schema".into(), json!(DIALECT));
        if let Some(desc) = &self.description {
            out.insert("description".into(), json!(desc));
        }
        if let Value::Object(root) = self.root.to_json() {
            out.extend(root);
        }
        if !self.defs.is_empty() {
            let defs: Map<String, Value> = self
                .defs
                .iter()
                .map(|(name, schema)| (name.clone(), schema.to_json()))
                .collect();
            out.insert("$defs".into(), Value::Object(defs));
        }
        Value::Object(out)
    }

    /// The JSON text the metadata and the runtime config carry.
    pub fn to_json_string(&self) -> String {
        serde_json::to_string(&self.to_json()).expect("a JSON value serializes")
    }

    /// The first definition, in the order the root reaches them, that refers
    /// to itself (directly or through others) and holds a secret field. Such
    /// a secret field would be at every depth of a value, while the runtime
    /// puts a secret's placeholder at the one path [`crate::secrets`] finds
    /// for it, so a frontend refuses the type.
    pub fn recursive_secret(&self) -> Option<&str> {
        // The definitions `name` reaches, itself only if it refers to itself.
        let reaches = |name: &str| -> Vec<&str> {
            let mut seen: Vec<&str> = Vec::new();
            let mut stack: Vec<&str> = Vec::new();
            if let Some(def) = self.defs.get(name) {
                def.refs(&mut stack);
            }
            while let Some(next) = stack.pop() {
                if seen.contains(&next) {
                    continue;
                }
                seen.push(next);
                if let Some(def) = self.defs.get(next) {
                    def.refs(&mut stack);
                }
            }
            seen
        };
        // The definitions the root reaches, in order.
        let mut order: Vec<&str> = Vec::new();
        let mut pending: Vec<&str> = Vec::new();
        self.root.refs(&mut pending);
        pending.reverse();
        while let Some(next) = pending.pop() {
            if order.contains(&next) {
                continue;
            }
            order.push(next);
            if let Some(def) = self.defs.get(next) {
                let mut refs = Vec::new();
                def.refs(&mut refs);
                pending.extend(refs.into_iter().rev());
            }
        }
        order.into_iter().find(|name| {
            reaches(name).contains(name)
                && Schema::Ref((*name).to_string()).holds_secret(&self.defs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_object_renders_its_properties_closed() {
        let doc = Document {
            root: Schema::Object(vec![
                Property::new(
                    "max_items",
                    Schema::Integer {
                        min: Some(1),
                        max: Some(500),
                    },
                    true,
                )
                .description(Some("Most items one order may hold.".into())),
                Property::new(
                    "promo",
                    Schema::Nullable(Box::new(Schema::Ref("Promo".into()))),
                    false,
                ),
                Property::new(
                    "api_key",
                    Schema::Secret {
                        name: "StripeKey".into(),
                        optional: false,
                    },
                    false,
                ),
            ]),
            defs: BTreeMap::from([(
                "Promo".to_string(),
                Schema::Object(vec![Property::new("code", Schema::string(), true)]),
            )]),
            description: None,
        };
        assert_eq!(
            doc.to_json(),
            json!({
                "$schema": DIALECT,
                "type": "object",
                "properties": {
                    "max_items": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 500,
                        "description": "Most items one order may hold.",
                    },
                    "promo": {"anyOf": [{"$ref": "#/$defs/Promo"}, {"type": "null"}]},
                    "api_key": {
                        "x-encore-secret": "StripeKey",
                        "description": "Read from the secret StripeKey.",
                    },
                },
                "required": ["max_items"],
                "additionalProperties": false,
                "$defs": {
                    "Promo": {
                        "type": "object",
                        "properties": {"code": {"type": "string"}},
                        "required": ["code"],
                        "additionalProperties": false,
                    },
                },
            })
        );
    }

    #[test]
    fn a_secret_is_found_through_references_and_collections() {
        let secret = Schema::Secret {
            name: "StripeKey".into(),
            optional: false,
        };
        let defs = BTreeMap::from([
            (
                "Card".to_string(),
                Schema::Object(vec![
                    Property::new("kind", Schema::Const(json!("card")), true),
                    Property::new("api_key", secret, false),
                ]),
            ),
            (
                // Refers to itself, and holds no secret.
                "Node".to_string(),
                Schema::Object(vec![Property::new(
                    "children",
                    Schema::array(Schema::Ref("Node".into())),
                    true,
                )]),
            ),
        ]);
        let card = Schema::Ref("Card".into());
        assert!(card.holds_secret(&defs));
        assert!(
            Schema::OneOf(vec![Schema::Const(json!("none")), card.clone()]).holds_secret(&defs)
        );
        assert!(
            Schema::Map {
                values: Box::new(Schema::Nullable(Box::new(card)))
            }
            .holds_secret(&defs)
        );
        assert!(!Schema::Ref("Node".into()).holds_secret(&defs));
        assert!(!Schema::array(Schema::string()).holds_secret(&defs));
    }

    #[test]
    fn a_secret_in_a_recursive_definition_is_found() {
        let secret = Schema::Secret {
            name: "Key".into(),
            optional: false,
        };
        let doc = |defs: Vec<(&str, Schema)>| Document {
            root: Schema::Object(vec![Property::new("tree", Schema::Ref("A".into()), true)]),
            defs: defs.into_iter().map(|(n, s)| (n.to_string(), s)).collect(),
            description: None,
        };
        let opt = |name: &str| Schema::Nullable(Box::new(Schema::Ref(name.into())));
        // `A { next: Option<A>, key: Secret }`.
        let direct = doc(vec![(
            "A",
            Schema::Object(vec![
                Property::new("next", opt("A"), false),
                Property::new("key", secret.clone(), false),
            ]),
        )]);
        assert_eq!(direct.recursive_secret(), Some("A"));
        // Through another definition, the secret in the other: the first the
        // root reaches is named.
        let mutual = doc(vec![
            (
                "A",
                Schema::Object(vec![Property::new("b", Schema::Ref("B".into()), true)]),
            ),
            (
                "B",
                Schema::Object(vec![
                    Property::new("a", opt("A"), false),
                    Property::new("key", secret.clone(), false),
                ]),
            ),
        ]);
        assert_eq!(mutual.recursive_secret(), Some("A"));
        // A secret beside a recursive definition, or recursion without one.
        let beside = doc(vec![
            (
                "A",
                Schema::Object(vec![
                    Property::new("node", Schema::Ref("Node".into()), true),
                    Property::new("key", secret, false),
                ]),
            ),
            (
                "Node",
                Schema::Object(vec![Property::new(
                    "children",
                    Schema::array(Schema::Ref("Node".into())),
                    true,
                )]),
            ),
        ]);
        assert_eq!(beside.recursive_secret(), None);
    }

    #[test]
    fn integer_bounds_beyond_i64_render_as_u64() {
        let s = Schema::Integer {
            min: Some(0),
            max: Some(u64::MAX as i128),
        };
        assert_eq!(
            s.to_json(),
            json!({"type": "integer", "minimum": 0, "maximum": u64::MAX})
        );
    }
}
