//! Generate the editor schema from the shape used by the loader. Refresh with
//! UPDATE_INFRA_SCHEMA=1 cargo test -p encore-runtimecfg --test infra_schema
//! and copy the result to encoredev/www/public/schemas/v2/infra.schema.json.
use serde_json::{Value, json};

#[test]
fn editor_schema_is_current() {
    let mut schema: Value =
        serde_json::from_str(include_str!("../resources/infra.schema.source.json")).unwrap();
    schema["$comment"] = json!(
        "Generated from infra.schema.source.json by encore-runtimecfg/tests/infra_schema.rs."
    );
    fields(&mut schema);
    for (name, def) in schema["$defs"].as_object_mut().unwrap() {
        if !matches!(name.as_str(), "env_ref" | "env_string") {
            fields(def);
        }
    }
    // Keep the original, stricter env_ref for credentials.
    let mut ordinary = schema["$defs"]["env_ref"].clone();
    ordinary["properties"]["default"] = json!({
        "description":"A literal of the field's type, used when the variable is missing or empty."
    });
    schema["$defs"]["env_with_default"] = ordinary;
    let expression = r"\$\{[A-Za-z_][A-Za-z0-9_.]*(:-[^{}]*)?\}";
    schema["$defs"]["env"] = json!({"anyOf": [
        {"$ref": "#/$defs/env_with_default"},
        {"type": "string", "pattern": format!("^{expression}$")}
    ]});
    schema["$defs"]["interpolated"] = json!({"anyOf": [
        {"$ref": "#/$defs/env_with_default"},
        {"type": "string", "pattern": expression}
    ]});
    schema["$defs"]["env_string"]["anyOf"][0]["not"] =
        json!({"pattern": r"^\$\{[A-Za-z_][A-Za-z0-9_.]*:-"});

    for kind in ["string", "integer", "boolean"] {
        schema["$defs"][format!("input_{kind}")] = json!({"anyOf": [
            {"type": kind}, {"$ref": "#/$defs/env"}
        ]});
    }

    schema.sort_all_objects();
    let path = "resources/infra.schema.json";
    if std::env::var_os("UPDATE_INFRA_SCHEMA").is_some() {
        std::fs::write(path, serde_json::to_string_pretty(&schema).unwrap() + "\n").unwrap();
    }
    let published: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert!(
        schema == published,
        "stale {path}: run UPDATE_INFRA_SCHEMA=1 cargo test -p encore-runtimecfg --test infra_schema"
    );
}

// Wrap value positions, leaving constraints on literal values in place.
fn field(schema: &mut Value) {
    if schema["x-encore-deferred"] == true {
        // The packed secrets map also accepts a single secret reference.
        schema["anyOf"][0]["not"] = json!({"required":["$env"]});
        schema["anyOf"].as_array_mut().unwrap().push(json!({
            "type":"string", "pattern":r"^\$\{[A-Za-z_][A-Za-z0-9_.]*\}$"
        }));
        return;
    }
    if !schema.is_object()
        || schema["x-encore-literal"] == true
        || schema["$ref"] == "#/$defs/env_string"
    {
        return;
    }
    fields(schema);
    let mut literal = schema.take();
    *schema = json!({});
    for key in ["description", "default"] {
        if let Some(annotation) = literal.as_object_mut().unwrap().remove(key) {
            schema[key] = annotation;
        }
    }
    if let Some(kind @ ("string" | "integer" | "boolean")) = literal["type"].as_str()
        && literal.as_object().unwrap().len() == 1
    {
        schema["$ref"] = json!(format!("#/$defs/input_{kind}"));
        return;
    }
    let reference = if literal.get("pattern").is_some()
        || literal["oneOf"]
            .as_array()
            .is_some_and(|options| options.iter().any(|s| s.get("pattern").is_some()))
    {
        "#/$defs/interpolated"
    } else {
        "#/$defs/env"
    };
    schema["anyOf"] = json!([literal, {"$ref": reference}]);
}

fn fields(schema: &mut Value) {
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for child in props.values_mut() {
            field(child);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(child) = schema.get_mut(key) {
            field(child);
        }
    }
    // A type supplied at startup may satisfy more than one tagged branch
    // in the editor. The loader selects the variant after substitution.
    if schema["oneOf"].as_array().is_some_and(|branches| {
        branches
            .iter()
            .all(|b| b["properties"].get("type").is_some())
    }) {
        schema["anyOf"] = schema.as_object_mut().unwrap().remove("oneOf").unwrap();
    }
    for keyword in ["oneOf", "anyOf", "allOf"] {
        for branch in schema
            .get_mut(keyword)
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            fields(branch);
        }
    }
    // Defer conditional validation when the condition depends on an input.
    if let Some(method) = schema.pointer_mut("/if/not/properties/auth_method") {
        field(method);
    }
    if let Some(endpoint) = schema.pointer_mut("/then/properties/endpoint") {
        endpoint["type"] = json!("string");
        field(endpoint);
    }
}
