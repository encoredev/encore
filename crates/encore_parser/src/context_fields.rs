//! Request Context fields (ADR 0009), whatever language declares them: the
//! schema of a field's type, dispatched to the frontend of the declaring
//! file, and the check that a `Named` Bind's type is the declaration's.
//!
//! A field's value crosses services as JSON, possibly between languages, so
//! what a `Named` Bind and the declaration must agree on is the JSON the
//! value is, not the type's name: their schemas are compared with the names
//! of definitions and the descriptions left out.

use std::collections::HashMap;

use salsa::Accumulator;
use serde_json::{Map, Value};

use crate::db::Db;
use crate::ir::{Diagnostic, ErrorCode, Resource, ResourceKind};
use crate::queries::{Diag, FileRole, SourceFile, Workspace, module_items, positions};

/// The JSON Schema of the type the field Bind `bind`, in `file`, is declared
/// with: a declaration's or a `Named` Bind's. `None` when the type cannot be
/// described, which the frontend reports, or when the language declares no
/// fields.
///
/// `at` is an offset in the Bind's constructor call, for a language whose
/// file may declare two Binds of one name: Rust, in inline modules.
pub fn bind_schema(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    bind: &str,
    at: u32,
) -> Option<String> {
    match file.role(db) {
        FileRole::Go => {
            crate::go::config::go_context_field_schema(db, ws, file, bind.to_string()).clone()
        }
        FileRole::Python => {
            crate::py::config::py_context_field_schema(db, ws, file, bind.to_string()).clone()
        }
        FileRole::TypeScript => {
            crate::ts::config::ts_context_field_schema(db, ws, file, bind.to_string()).clone()
        }
        FileRole::Rust => {
            crate::rs::config::rs_context_field_schema(db, ws, file, bind.to_string(), at).clone()
        }
        _ => None,
    }
}

/// Validation of the app's context fields beyond what every resource gets
/// (a kebab-case name, unique in the app, and a `Named` Bind naming a
/// declared one): each declaration's type can be described, and each
/// `Named` Bind's type has the declaration's schema.
#[salsa::tracked]
pub fn validate_context_fields(db: &dyn Db, ws: Workspace) {
    // Each name's first declaration, with its schema; a second is reported
    // as a duplicate.
    let mut declared: HashMap<String, (crate::queries::Item<'_>, Option<String>)> = HashMap::new();
    for &file in ws.files(db) {
        for &item in module_items(db, ws, file) {
            let Resource::ContextField(_) = item.data(db) else {
                continue;
            };
            let Some(bind) = item.bind_name(db).as_deref() else {
                continue;
            };
            let schema = bind_schema(db, ws, file, bind, item.context_range(db).lo);
            declared
                .entry(item.name(db).clone())
                .or_insert((item, schema));
        }
    }
    for &file in ws.files(db) {
        let binds = crate::usage::named_binds(db, ws, file);
        if !binds
            .iter()
            .any(|b| b.resource.kind == ResourceKind::ContextField)
        {
            continue;
        }
        let positions = positions(db, file);
        for bind in binds {
            if bind.resource.kind != ResourceKind::ContextField {
                continue;
            }
            let name = &bind.resource.name;
            // A name no field has is reported as unknown elsewhere, and a
            // schema that is `None` by its frontend, which says why.
            let Some((item, Some(schema))) = declared.get(name) else {
                continue;
            };
            let range = positions.get(bind.node_id.0 as usize).map(|e| e.range);
            let at = range.map_or(0, |r| r.lo);
            let Some(stated) = bind_schema(db, ws, file, &bind.bind_name, at) else {
                continue;
            };
            if same_value(schema, &stated) {
                continue;
            }
            Diag(
                Diagnostic::error(
                    ErrorCode::UnknownNamedResource,
                    format!(
                        "context field \"{name}\" is bound by name with a type that differs from \
                         its declaration; use a type with the same JSON shape"
                    ),
                    range,
                )
                .with_note(
                    "declared here",
                    Some(item.name_range(db)),
                    Some(item.context_range(db)),
                ),
            )
            .accumulate(db);
        }
    }
}

/// Whether two JSON Schemas describe the same values, as far as their
/// structure says: definitions inlined, so what a type is named does not
/// matter, and descriptions left out.
fn same_value(a: &str, b: &str) -> bool {
    match (shape(a), shape(b)) {
        (Some(a), Some(b)) => a == b,
        // A schema that does not parse is not ours; nothing to compare.
        _ => true,
    }
}

/// A schema's structure: [`same_value`]'s form of it.
fn shape(schema: &str) -> Option<Value> {
    let Value::Object(root) = serde_json::from_str::<Value>(schema).ok()? else {
        return None;
    };
    let defs = match root.get("$defs") {
        Some(Value::Object(defs)) => defs.clone(),
        _ => Map::new(),
    };
    Some(inline(&Value::Object(root), &defs, &mut Vec::new()))
}

/// The keywords whose arrays are sets: their order says nothing of which
/// values match, so properties required in another order, or the variants of
/// a union, are the same shape. (`prefixItems` is a tuple's, whose order is
/// its positions'.)
const UNORDERED: &[&str] = &["required", "enum", "type", "anyOf", "oneOf", "allOf"];

/// `value` with each `$ref` replaced by the definition it names, and
/// `description`, `$schema` and `$defs` left out. A reference back into a
/// definition being inlined becomes how many levels up it points, which two
/// recursive types of one shape share whatever their names.
///
/// Its objects' keys are in order and the arrays of [`UNORDERED`] keywords
/// sorted, so that two schemas of one shape are equal however their sources
/// order them.
fn inline(value: &Value, defs: &Map<String, Value>, stack: &mut Vec<String>) -> Value {
    match value {
        Value::Object(object) => {
            if let Some(Value::String(target)) = object.get("$ref") {
                let name = target.strip_prefix("#/$defs/").unwrap_or(target);
                if let Some(depth) = stack.iter().rev().position(|n| n == name) {
                    return serde_json::json!({ "$recursive": depth });
                }
                let Some(def) = defs.get(name) else {
                    return value.clone();
                };
                stack.push(name.to_string());
                let out = inline(def, defs, stack);
                stack.pop();
                return out;
            }
            let mut keys: Vec<_> = object.iter().collect();
            keys.sort_by_key(|(key, _)| key.as_str());
            let mut out = Map::new();
            for (key, child) in keys {
                match key.as_str() {
                    "description" | "$schema" | "$defs" => {}
                    // Property names are the value's, not keywords.
                    "properties" => {
                        let Value::Object(props) = child else {
                            out.insert(key.clone(), child.clone());
                            continue;
                        };
                        let mut props: Vec<_> = props.iter().collect();
                        props.sort_by_key(|(name, _)| name.as_str());
                        let props = props
                            .into_iter()
                            .map(|(name, schema)| (name.clone(), inline(schema, defs, stack)))
                            .collect();
                        out.insert(key.clone(), Value::Object(props));
                    }
                    key if UNORDERED.contains(&key) && child.is_array() => {
                        let Value::Array(items) = inline(child, defs, stack) else {
                            unreachable!("an array inlines to an array");
                        };
                        // Keys in order, so equal items serialize alike.
                        let mut items: Vec<(String, Value)> =
                            items.into_iter().map(|v| (v.to_string(), v)).collect();
                        items.sort_by(|a, b| a.0.cmp(&b.0));
                        out.insert(
                            key.to_string(),
                            Value::Array(items.into_iter().map(|(_, v)| v).collect()),
                        );
                    }
                    _ => {
                        out.insert(key.clone(), inline(child, defs, stack));
                    }
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(|v| inline(v, defs, stack)).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_descriptions_do_not_matter() {
        let declared = r##"{
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "description": "The signed-in user.",
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "The user's id." },
                "org": { "$ref": "#/$defs/Org" }
            },
            "$defs": { "Org": { "type": "object", "properties": { "id": { "type": "string" } } } }
        }"##;
        let named = r##"{
            "type": "object",
            "properties": {
                "id": { "type": "string" },
                "org": { "$ref": "#/$defs/Tenant" }
            },
            "$defs": { "Tenant": { "type": "object", "properties": { "id": { "type": "string" } } } }
        }"##;
        assert!(same_value(declared, named));
    }

    #[test]
    fn a_property_named_description_is_kept() {
        let a = r#"{ "type": "object", "properties": { "description": { "type": "string" } } }"#;
        let b = r#"{ "type": "object", "properties": {} }"#;
        assert!(!same_value(a, b));
    }

    #[test]
    fn shapes_that_differ_differ() {
        let a = r#"{ "type": "object", "properties": { "id": { "type": "string" } } }"#;
        let b = r#"{ "type": "object", "properties": { "id": { "type": "integer" } } }"#;
        assert!(!same_value(a, b));
    }

    #[test]
    fn the_order_of_what_is_a_set_does_not_matter() {
        let a = r#"{ "type": "object",
            "properties": { "id": { "type": "string" }, "org": { "type": ["string", "null"] },
                "role": { "enum": ["admin", "member"] },
                "plan": { "oneOf": [{ "type": "string" }, { "type": "object",
                    "properties": { "seats": { "type": "integer" }, "tier": { "type": "string" } },
                    "required": ["seats", "tier"] }] } },
            "required": ["id", "org", "role"] }"#;
        let b = r#"{ "required": ["role", "id", "org"],
            "properties": {
                "plan": { "oneOf": [{ "required": ["tier", "seats"], "type": "object",
                    "properties": { "tier": { "type": "string" }, "seats": { "type": "integer" } } },
                    { "type": "string" }] },
                "role": { "enum": ["member", "admin"] },
                "org": { "type": ["null", "string"] }, "id": { "type": "string" } },
            "type": "object" }"#;
        assert!(same_value(a, b));
    }

    #[test]
    fn a_tuple_s_order_matters() {
        let a =
            r#"{ "type": "array", "prefixItems": [{ "type": "string" }, { "type": "integer" }] }"#;
        let b =
            r#"{ "type": "array", "prefixItems": [{ "type": "integer" }, { "type": "string" }] }"#;
        assert!(!same_value(a, b));
    }

    #[test]
    fn recursive_types_of_one_shape_match() {
        let a = r##"{ "$ref": "#/$defs/Node", "$defs": { "Node": { "type": "object",
            "properties": { "next": { "$ref": "#/$defs/Node" } } } } }"##;
        let b = r##"{ "$ref": "#/$defs/Link", "$defs": { "Link": { "type": "object",
            "properties": { "next": { "$ref": "#/$defs/Link" } } } } }"##;
        assert!(same_value(a, b));
    }
}
