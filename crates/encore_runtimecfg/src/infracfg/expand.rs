//! Expand infra-config values before deserializing them. The schema tells us
//! which strings must stay strings ("001", "false"), which are deferred
//! credentials, and which JSON belongs to the application.
use std::collections::HashSet;
use std::env::VarError;
use std::sync::LazyLock;

use encore_appconfig::validate::PatternCache;
use regex_automata::{
    Input,
    dfa::{Automaton, dense},
};
use serde::de::Error as _;
use serde_json::{Error, Value, json};

use super::InfraConfig;
use crate::env_vars::{RESERVED_PREFIX, is_valid_name};

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../resources/infra.schema.source.json"))
        .expect("valid infra config schema")
});
static PATTERNS: LazyLock<PatternCache> = LazyLock::new(PatternCache::default);

/// During preflight the known pieces (including defaults) must admit some
/// completion. A missing variable may supply any number of bytes, including
/// zero. In the pattern's automaton that means all states reachable from the
/// current ones. The same test works for host names, ports and URL schemes.
fn can_complete(pattern: &str, known: &str, gaps: &[usize]) -> bool {
    let dfa = dense::DFA::new(pattern).expect("valid infra schema pattern");
    let start = dfa
        .start_state_forward(&Input::new(b""))
        .expect("unanchored search");
    let alphabet: Vec<_> = dfa
        .byte_classes()
        .representatives(..)
        .filter_map(|unit| unit.as_u8())
        .collect();
    let mut states = vec![start];
    let mut gaps = gaps.iter().copied().peekable();
    for pos in 0..=known.len() {
        if gaps.next_if_eq(&pos).is_some() {
            let mut seen: HashSet<_> = states.iter().copied().collect();
            let mut pending = std::mem::take(&mut states);
            while let Some(state) = pending.pop() {
                for &byte in &alphabet {
                    let next = dfa.next_state(state, byte);
                    if dfa.is_match_state(next) {
                        return true;
                    }
                    if !dfa.is_dead_state(next) && seen.insert(next) {
                        pending.push(next);
                    }
                }
            }
            states.extend(seen);
        }
        let Some(&byte) = known.as_bytes().get(pos) else {
            break;
        };
        for state in &mut states {
            *state = dfa.next_state(*state, byte);
            if dfa.is_match_state(*state) {
                return true;
            }
        }
        states.retain(|&s| !dfa.is_dead_state(s));
        if states.is_empty() {
            return false;
        }
    }
    states
        .iter()
        .any(|&s| dfa.is_match_state(dfa.next_eoi_state(s)))
}

fn string_pattern(schema: &Value) -> Option<&str> {
    schema["pattern"].as_str().or_else(|| {
        schema["oneOf"]
            .as_array()?
            .iter()
            .find_map(|s| s["pattern"].as_str())
    })
}

// A discriminator's own schema describes only one of the possible tags.
// The enclosing object chooses the variant once the tag has been resolved.
fn matches_field(path: &str, schema: &Value, value: &Value) -> bool {
    path.ends_with(".type") || PATTERNS.matches_field(&SCHEMA, schema, value)
}

/// Parse a self-hosted infra config with the container's environment. A
/// reference to a credential stays a reference for the supervisor to scope.
pub fn parse(
    json: &str,
    lookup: impl Fn(&str) -> Result<String, VarError>,
) -> Result<InfraConfig, Error> {
    let mut config: Value = serde_json::from_str(json)?;
    let inputs = resolve(&mut config, Some(&lookup))?;
    serde_path_to_error::deserialize(config).map_err(|err| {
        // Serde errors (unknown variants, out-of-range numbers, etc.) may
        // include the offending value. Never repeat an environment value.
        let path = err.path().to_string();
        for EnvInput {
            path: field, name, ..
        } in &inputs
        {
            if path.starts_with(field) || field.starts_with(&path) || path == "." {
                return Error::custom(format!(
                    "{field}: invalid value from environment variable {name}"
                ));
            }
        }
        // A decoder error can also echo a literal credential. Only the
        // field path is suitable for the supervisor's startup log.
        Error::custom(format!("{path}: invalid infra config value"))
    })
}

struct Reference<'a> {
    name: &'a str,
    default: Option<DefaultValue<'a>>,
}

enum DefaultValue<'a> {
    Text(&'a str),
    Json(&'a Value),
}

/// Read one expression at the start of the string. The first closing brace
/// ends it. Structured defaults can use the object form instead.
fn expression(text: &str) -> Option<(Reference<'_>, usize)> {
    let (body, _) = text.strip_prefix("${")?.split_once('}')?;
    let (name, default) = match body.split_once(":-") {
        Some((_, value)) if value.contains("${") => return None,
        Some((name, value)) => (name, Some(DefaultValue::Text(value))),
        None => (body, None),
    };
    is_valid_name(name).then_some((Reference { name, default }, body.len() + 3))
}

/// Quote text from an app's .env files when writing it into an infra config.
pub fn escape_literal(text: &str) -> String {
    let mut out = String::new();
    let mut start = 0;
    for (at, _) in text.match_indices("${") {
        if expression(&text[at..]).is_none() {
            continue;
        }
        out.push_str(&text[start..at]);
        out.push('$');
        start = at;
    }
    out.push_str(&text[start..]);
    out
}

fn schema_for(schema: &Value) -> &Value {
    match schema["$ref"].as_str() {
        Some(reference) => SCHEMA
            .pointer(reference.strip_prefix('#').expect("local schema reference"))
            .expect("known schema reference"),
        None => schema,
    }
}

// Find a field on an object, its base (OTLP receivers), or the selected
// variant of a tagged union. Resolve the tag itself before its siblings.
fn property<'a>(schema: &'a Value, key: &str, tag: Option<&str>) -> Option<&'a Value> {
    let schema = schema_for(schema);
    if let Some(field) = schema["properties"].get(key) {
        return Some(field);
    }
    for keyword in ["allOf", "oneOf", "anyOf"] {
        for branch in schema[keyword].as_array().into_iter().flatten() {
            let kind = &branch["properties"]["type"];
            let expected = kind["const"].as_str().or_else(|| kind["enum"][0].as_str());
            // During inspection a discriminator can itself be a reference.
            // Look for its sibling fields across all possible variants.
            if key != "type" && tag.is_some() && expected.is_some() && tag != expected {
                continue;
            }
            if let Some(field) = property(branch, key, tag) {
                return Some(field);
            }
        }
    }
    schema.get("additionalProperties").filter(|p| p.is_object())
}

fn reference<'a>(value: &'a Value, path: &str) -> Result<Option<Reference<'a>>, Error> {
    if let Some(env) = value.get("$env") {
        let default = value.get("default").map(DefaultValue::Json);
        if value.as_object().unwrap().len() != 1 + usize::from(default.is_some())
            || env.as_str().is_none_or(str::is_empty)
        {
            return Err(Error::custom(format!(
                "{path}: expected $env with a non-empty variable name and an optional default"
            )));
        }
        Ok(env.as_str().map(|name| Reference { name, default }))
    } else {
        Ok(value.as_str().and_then(|s| {
            let (reference, len) = expression(s)?;
            (s.len() == len).then_some(reference)
        }))
    }
}

// An injected object is data. In particular a nested $env must not
// become a deferred credential when Serde reads it as an EnvString.
fn contains_reference(value: &Value, schema: &Value) -> bool {
    if schema["x-encore-literal"] == true {
        return false;
    }
    let schema = schema_for(schema);
    match value {
        Value::Array(items) => items
            .iter()
            .any(|item| contains_reference(item, &schema["items"])),
        Value::Object(map) => {
            let tag = value["type"].as_str();
            map.contains_key("$env")
                || map.iter().any(|(key, item)| {
                    property(schema, key, tag).is_some_and(|field| contains_reference(item, field))
                })
        }
        _ => false,
    }
}

// A credential copied into an ordinary field would survive the supervisor's
// removal of its source variable from a service's environment. Collect names
// before any lookup, regardless of field order. Consider all variants because
// even the discriminator may come from the environment.
fn collect_deferred(value: &Value, schema: &Value, names: &mut HashSet<String>) {
    if schema["x-encore-literal"] == true {
        return;
    }
    let schema = schema_for(schema);
    if schema["x-encore-deferred"] == true
        && let Ok(Some(reference)) = reference(value, "")
    {
        names.insert(reference.name.to_owned());
        return;
    }
    for keyword in ["allOf", "oneOf", "anyOf"] {
        for branch in schema[keyword].as_array().into_iter().flatten() {
            collect_deferred(value, branch, names);
        }
    }
    match value {
        Value::Array(items) => {
            if let Some(child) = schema.get("items") {
                for item in items {
                    collect_deferred(item, child, names);
                }
            }
        }
        Value::Object(map) => {
            let extra = schema.get("additionalProperties").filter(|p| p.is_object());
            for (key, item) in map {
                if let Some(child) = schema["properties"].get(key).or(extra) {
                    collect_deferred(item, child, names);
                }
            }
        }
        _ => {}
    }
}

/// One use of an environment variable in an infra config. A build may
/// inspect the image's defaults but never needs the builder's environment.
pub struct EnvInput {
    pub name: String,
    pub path: String,
    pub secret: bool,
    /// The literal fallback from the file, never a value read from the environment.
    pub default: Option<Value>,
    schema: &'static Value,
}

impl EnvInput {
    pub fn kind(&self) -> &'static str {
        if self.secret {
            "secret"
        } else if is_string(self.schema) {
            "string"
        } else {
            self.schema["type"].as_str().unwrap_or("object")
        }
    }

    /// Check a supplied image default with the same conversion as startup.
    /// Never return the value, even in a diagnostic.
    pub fn accepts(&self, text: &str) -> bool {
        // The schema for a discriminator describes one variant only.
        // Which variants are permitted is checked when the tag is resolved.
        if self.secret
            || self.path.ends_with(".type")
            || (text.is_empty() && self.default.is_some())
        {
            return true;
        }
        convert(self.schema, text.to_owned()).is_ok_and(|v| {
            (!(self.path.ends_with(".max_connections") || self.path.ends_with(".min_connections"))
                || v.as_u64().is_some_and(|n| n <= i32::MAX as u64))
                && !contains_reference(&v, self.schema)
                && self.schema["enum"]
                    .as_array()
                    .is_none_or(|options| options.contains(&v))
                && self
                    .schema
                    .get("const")
                    .is_none_or(|expected| expected == &v)
                && v.as_f64().is_none_or(|n| {
                    self.schema["minimum"].as_f64().is_none_or(|min| n >= min)
                        && self.schema["maximum"].as_f64().is_none_or(|max| n <= max)
                })
        })
    }
}

/// Whether a whole value is supplied by the deployment environment.
pub fn is_reference(value: &Value) -> bool {
    matches!(reference(value, ""), Ok(Some(_)))
}

/// Check reference syntax, position and credential isolation without
/// resolving any references. Normalize credential references for the decoder.
pub fn inspect(config: &mut Value) -> Result<Vec<EnvInput>, Error> {
    resolve(config, None)
}

/// Run after schema validation so type errors have the schema's detailed
/// diagnostics before Serde tries to decode the known sections.
pub fn validate_known(mut known: Value, inputs: &[EnvInput]) -> Result<(), Error> {
    // The editor schema also checks sections with unknowns. Run the actual
    // decoder and mapping checks on the sections we can fully determine.
    // In particular, never ask map_with_env to open a packed secret map.
    if let Some(fields) = known.as_object_mut() {
        let has_gateways = fields.contains_key("gateways");
        for input in inputs {
            if (!input.secret && input.default.is_none()) || input.path == "secrets" {
                fields.remove(input.path.split(['.', '[']).next().unwrap_or_default());
            }
        }
        if !fields.contains_key("gateways") && has_gateways {
            fields.remove("hosted_gateways");
        }
    }
    let infra = serde_path_to_error::deserialize(known)
        .map_err(|err| Error::custom(format!("{}: invalid infra config value", err.path())))?;
    let runtime =
        super::map_with_env(infra, &|_| Err(VarError::NotPresent)).map_err(Error::custom)?;
    crate::check_routes(&runtime).map_err(Error::custom)?;
    crate::check_origins(&runtime).map_err(Error::custom)?;
    Ok(())
}

type Lookup<'a> = &'a dyn Fn(&str) -> Result<String, VarError>;

fn resolve(config: &mut Value, lookup: Option<Lookup<'_>>) -> Result<Vec<EnvInput>, Error> {
    let mut resolver = Resolver {
        lookup,
        inputs: Vec::new(),
        deferred: HashSet::new(),
    };
    collect_deferred(config, &SCHEMA, &mut resolver.deferred);
    resolver.expand(config, &SCHEMA, "")?;
    // Unknown pool sizes are references during inspection. Check them again
    // after conversion at startup, including pools supplied as whole objects.
    for (i, server) in config["sql_servers"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        for (name, db) in server["databases"].as_object().into_iter().flatten() {
            check_pool(
                db,
                &format!("sql_servers[{i}].databases.{name}"),
                &resolver.inputs,
            )?;
        }
    }
    for (name, db) in config["redis"].as_object().into_iter().flatten() {
        check_pool(db, &format!("redis.{name}"), &resolver.inputs)?;
    }
    Ok(resolver.inputs)
}

fn check_pool(db: &Value, path: &str, inputs: &[EnvInput]) -> Result<(), Error> {
    // A whole server or map may come from the environment. Its database
    // names are part of the injected value and must stay out of logs.
    let location = |field: &str| {
        let full = format!("{path}.{field}");
        match inputs.iter().find(|i| {
            full.strip_prefix(&i.path)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '[']))
        }) {
            Some(input) if input.path == full => {
                format!("{full} from environment variable {}", input.name)
            }
            Some(input) => format!(
                "{}: environment variable {}: {field}",
                input.path, input.name
            ),
            None => full,
        }
    };
    for key in ["min_connections", "max_connections"] {
        if db[key].is_number() && db[key].as_u64().is_none_or(|n| n > i32::MAX as u64) {
            return Err(Error::custom(format!(
                "{} must be a non-negative 32-bit integer",
                location(key)
            )));
        }
    }
    if let (Some(min), Some(max)) = (
        db["min_connections"].as_i64(),
        db["max_connections"].as_i64(),
    ) && min > max
    {
        return Err(Error::custom(format!(
            "{} must be at least min_connections",
            location("max_connections")
        )));
    }
    Ok(())
}

struct Resolver<'a> {
    lookup: Option<Lookup<'a>>,
    inputs: Vec<EnvInput>,
    deferred: HashSet<String>,
}

// Defaults are literals. A default for a containing object must not sneak
// in a credential or a second reference through one of its members.
fn check_default(value: &Value, schema: &Value) -> Result<(), &'static str> {
    let schema = schema_for(schema);
    if schema["x-encore-deferred"] == true {
        return Err("cannot supply a secret field");
    }
    match value {
        Value::String(s) if s.contains("${") => return Err("cannot contain nested references"),
        Value::Object(map) => {
            if map.contains_key("$env") {
                return Err("cannot contain nested references");
            }
            for (key, item) in map {
                let child = property(schema, key, value["type"].as_str()).unwrap_or(&Value::Null);
                check_default(item, child)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                check_default(item, &schema["items"])?;
            }
        }
        _ => {}
    }
    Ok(())
}

impl DefaultValue<'_> {
    fn resolve(self, schema: &Value) -> Result<Value, String> {
        let text = match self {
            Self::Text(text) => text.to_owned(),
            Self::Json(Value::String(text)) => text.clone(),
            Self::Json(value) => value.to_string(),
        };
        let value = convert(schema, text).map_err(|expected| format!("must be {expected}"))?;
        if let Self::Json(literal) = self
            && literal != &value
        {
            return Err("must have the field's JSON type".into());
        }
        check_default(&value, schema)?;
        Ok(value)
    }
}

impl Resolver<'_> {
    fn read(
        &mut self,
        path: &str,
        reference: Reference<'_>,
        schema: &'static Value,
        whole: bool,
    ) -> Result<Option<Value>, Error> {
        let Reference { name, default } = reference;
        if name.starts_with(RESERVED_PREFIX) || self.deferred.contains(name) {
            return Err(Error::custom(format!(
                "{path}: environment variable {name} is reserved or used as a secret and cannot be copied into an ordinary field"
            )));
        }
        let default = default
            .map(|d| d.resolve(schema))
            .transpose()
            .map_err(|problem| Error::custom(format!("{path}: default for {name} {problem}")))?;
        if whole
            && let Some(value) = &default
            && !matches_field(path, schema, value)
        {
            return Err(Error::custom(format!("{path}: invalid default for {name}")));
        }
        self.inputs.push(EnvInput {
            path: path.into(),
            name: name.into(),
            secret: false,
            default: default.clone(),
            schema,
        });
        let Some(lookup) = self.lookup else {
            return Ok(default);
        };
        let text = match lookup(name) {
            Ok(text) if text.is_empty() && default.is_some() => return Ok(default),
            Err(VarError::NotPresent) if default.is_some() => return Ok(default),
            Ok(text) => text,
            Err(err) => {
                let reason = match err {
                    VarError::NotPresent => "is not set",
                    VarError::NotUnicode(_) => "is not valid Unicode",
                };
                return Err(Error::custom(format!(
                    "{path}: environment variable {name} {reason}"
                )));
            }
        };
        if !whole {
            return Ok(Some(Value::String(text)));
        }
        let resolved = convert(schema, text).map_err(|expected| {
            Error::custom(format!(
                "{path}: environment variable {name} must contain {expected}"
            ))
        })?;
        if contains_reference(&resolved, schema) {
            return Err(Error::custom(format!(
                "{path}: environment variable {name} must not contain nested $env references"
            )));
        }
        if !matches_field(path, schema, &resolved) {
            return Err(Error::custom(format!(
                "{path}: invalid value from environment variable {name}"
            )));
        }
        Ok(Some(resolved))
    }

    fn expand(
        &mut self,
        value: &mut Value,
        field: &'static Value,
        path: &str,
    ) -> Result<(), Error> {
        if field["x-encore-literal"] == true {
            return Ok(());
        }
        let schema = schema_for(field);
        let deferred = schema["x-encore-deferred"] == true;
        if let Some(reference) = reference(value, path)? {
            let name = reference.name;
            if matches!(
                name,
                crate::RUNTIME_CONFIG_ENV
                    | crate::RUNTIME_CONFIG_PATH_ENV
                    | crate::INFRA_CONFIG_PATH_ENV
            ) {
                return Err(Error::custom(format!(
                    "{path}: environment variable {name} is reserved for loading the runtime config"
                )));
            }
            if self.lookup.is_none() && !is_valid_name(name) {
                return Err(Error::custom(format!(
                    "{path}: invalid environment variable name"
                )));
            }
            if deferred {
                if reference.default.is_some() {
                    return Err(Error::custom(format!(
                        "{path}: default for {name} is not allowed in a secret field"
                    )));
                }
                if self.lookup.is_none() {
                    self.inputs.push(EnvInput {
                        path: path.into(),
                        name: name.into(),
                        secret: true,
                        default: None,
                        schema,
                    });
                }
                *value = json!({"$env": name});
            } else if let Some(resolved) = self.read(path, reference, schema, true)? {
                *value = resolved;
            }
            return Ok(());
        }

        match value {
            Value::String(text) if text.contains("${") => {
                let mut out = String::new();
                let mut start = 0;
                let mut gaps = Vec::new();
                let first = self.inputs.len();
                for (at, _) in text.match_indices("${") {
                    let Some((reference, len)) = expression(&text[at..]) else {
                        if !text[..at].ends_with('$')
                            && !text[at..].starts_with(crate::env_vars::SECRET_REF_OPEN)
                            && (self.lookup.is_none() || text[at..].contains(":-"))
                        {
                            return Err(Error::custom(format!(
                                "{path}: invalid environment reference"
                            )));
                        }
                        continue;
                    };
                    let name = reference.name;
                    if text[..at].ends_with('$') {
                        out.push_str(&text[start..at - 1]);
                        start = at;
                    } else {
                        if deferred || !is_string(schema) {
                            return Err(Error::custom(format!(
                                "{path}: environment variable {name} must replace the entire value"
                            )));
                        }
                        out.push_str(&text[start..at]);
                        if let Some(Value::String(part)) =
                            self.read(path, reference, schema, false)?
                        {
                            out.push_str(&part);
                        } else {
                            gaps.push(out.len());
                        }
                        start = at + len;
                    }
                }
                out.push_str(&text[start..]);
                let inputs = &self.inputs[first..];
                if gaps.is_empty() {
                    *text = out;
                    if !inputs.is_empty() && !matches_field(path, schema, value) {
                        let names = inputs
                            .iter()
                            .map(|i| i.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        return Err(Error::custom(format!(
                            "{path}: invalid interpolation using {names}"
                        )));
                    }
                } else if let Some(pattern) = string_pattern(schema) {
                    gaps.dedup();
                    if !can_complete(pattern, &out, &gaps) {
                        return Err(Error::custom(format!(
                            "{path}: interpolation cannot match the pattern `{pattern}`"
                        )));
                    }
                }
            }
            Value::Object(map) => {
                // A map entry named "type" is just another entry.
                let tagged = !schema["additionalProperties"].is_object();
                if tagged
                    && let Some(tag) = map.get_mut("type")
                    && let Some(kind) = property(schema, "type", None)
                {
                    self.expand(tag, kind, &format!("{path}.type"))?;
                }
                let tag = map
                    .get("type")
                    .filter(|value| self.lookup.is_some() || !is_reference(value))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                for (key, item) in map {
                    if tagged && key == "type" {
                        continue;
                    }
                    if let Some(child) = property(schema, key, tag.as_deref()) {
                        let path = if path.is_empty() {
                            key.clone()
                        } else {
                            format!("{path}.{key}")
                        };
                        self.expand(item, child, &path)?;
                    }
                }
            }
            Value::Array(items) => {
                let child = schema.get("items").or_else(|| {
                    schema["oneOf"]
                        .as_array()?
                        .iter()
                        .find_map(|s| s.get("items"))
                });
                if let Some(child) = child {
                    for (index, item) in items.iter_mut().enumerate() {
                        self.expand(item, child, &format!("{path}[{index}]"))?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn is_string(schema: &Value) -> bool {
    schema["type"] == "string"
        || schema["const"].is_string()
        || schema["enum"][0].is_string()
        || schema["oneOf"]
            .as_array()
            .is_some_and(|options| options.iter().any(|s| s["type"] == "string"))
}

fn convert(schema: &Value, text: String) -> Result<Value, &'static str> {
    if is_string(schema) {
        // NSQ accepts either a single address or a list of addresses.
        if schema["oneOf"].is_array() && text.trim_start().starts_with('[') {
            return serde_json::from_str::<Vec<String>>(&text)
                .map(Value::from)
                .map_err(|_| "a JSON list of hosts");
        }
        return Ok(Value::String(text));
    }
    let parsed = serde_json::from_str::<Value>(&text).ok();
    let kind = schema["type"].as_str().unwrap_or("object");
    let (valid, expected) = match kind {
        "integer" => (
            parsed.as_ref().is_some_and(|v| v.is_i64() || v.is_u64()),
            "an integer",
        ),
        "number" => (parsed.as_ref().is_some_and(Value::is_number), "a number"),
        "boolean" => (
            parsed.as_ref().is_some_and(Value::is_boolean),
            "true or false",
        ),
        "array" => (parsed.as_ref().is_some_and(Value::is_array), "a JSON array"),
        // A gateway's csrf setting is either an object or false.
        _ if schema["oneOf"][0]["const"] == false && parsed == Some(Value::Bool(false)) => {
            return Ok(Value::Bool(false));
        }
        _ => (
            parsed.as_ref().is_some_and(Value::is_object),
            "a JSON object",
        ),
    };
    parsed.filter(|_| valid).ok_or(expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infracfg::{EnvString, TelemetryDestination};

    #[test]
    fn partial_patterns_allow_only_possible_completions() {
        let host = r"^[a-zA-Z0-9.-]+(:[0-9]+)?$";
        assert!(can_complete(host, ":", &[0, 1]));
        assert!(can_complete(host, "a.db:12", &[1, 5, 7]));
        assert!(!can_complete(host, "a.db:12x", &[1, 5, 8]));
        assert!(!can_complete(host, "a.db::", &[5]));
        assert!(can_complete("^https?://", "://db", &[0]));
        assert!(!can_complete("^https?://", "ftp://", &[6]));
    }

    #[test]
    fn mounted_configs_check_whole_inputs_and_nested_constraints() {
        for (cfg, input) in [
            (
                json!({"redis":{"cache":{"host":"${INPUT}", "database_index":0}}}),
                "bad host",
            ),
            (json!({"metadata":{"env_type":"${INPUT}"}}), "invalid"),
            (json!({"tracing":{"sampling":{"ratio":"${INPUT}"}}}), "1.5"),
            (json!({"gateways":{"api":{"origins":"${INPUT}"}}}), "[]"),
            (
                json!({"redis":"${INPUT}"}),
                r#"{"cache":{"host":"bad host","database_index":0}}"#,
            ),
        ] {
            let err = parse(&cfg.to_string(), |_| Ok(input.to_owned()))
                .unwrap_err()
                .to_string();
            assert!(err.contains("INPUT") && !err.contains("bad host"), "{err}");
        }
    }

    #[test]
    fn constrained_templates_check_defaults_and_resolved_values() {
        for mut config in [
            json!({"redis":{"cache":{"host":"${HOST:-bad host}:${PORT}"}}}),
            json!({"sql_servers":[{"host":"${HOST}:${PORT:-oops}"}]}),
            json!({"redis":{"cache":{"host":"${HOST:-localhost}:${PORT:-bad}"}}}),
        ] {
            let err = inspect(&mut config).err().expect("invalid fallback");
            assert!(err.to_string().contains(".host"), "{err}");
        }

        let mut config = json!({"redis":{"cache":{
            "host":"${HOST:-localhost}:${PORT}", "database_index":0
        }}});
        inspect(&mut config).unwrap();
        let config = config.to_string();
        let redis = parse(&config, |name| match name {
            "HOST" => Err(VarError::NotPresent),
            "PORT" => Ok("6379".into()),
            _ => panic!("unexpected lookup"),
        })
        .unwrap()
        .redis
        .unwrap();
        assert_eq!(redis["cache"].host, "localhost:6379");
        let err = parse(&config, |name| match name {
            "HOST" => Ok("private value".into()),
            _ => Ok("6379".into()),
        })
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("redis.cache.host") && err.contains("HOST"),
            "{err}"
        );
        assert!(!err.contains("private"), "{err}");
    }

    #[test]
    fn missing_and_empty_inputs_use_typed_defaults() {
        let config = json!({
            "metadata": {"app_id":"${ID:-001}", "env_name":"$${LITERAL:-abc}"},
            "hosted_services":{"$env":"SERVICES","default":["orders"]},
            "tracing":{"sampling":{"ratio":"${RATIO:-0.5}"}},
            "sql_servers":[{
                "host":"${HOST:-localhost}:${PORT:-5432}",
                "tls_config":{"disabled":"${NO_TLS:-true}"},
                "databases":{"orders":{
                    "username":{"$env":"USER","default":"app"},
                    "max_connections":{"$env":"POOL","default":20}
                }}
            }]
        })
        .to_string();
        for empty in [true, false] {
            let cfg = parse(&config, |name| match name {
                "PORT" => Ok("5433".into()),
                _ if empty => Ok(String::new()),
                _ => Err(VarError::NotPresent),
            })
            .unwrap();
            let meta = cfg.metadata.unwrap();
            assert_eq!(meta.app_id.unwrap(), "001");
            assert_eq!(meta.env_name.unwrap(), "${LITERAL:-abc}");
            assert_eq!(cfg.hosted_services.unwrap(), ["orders"]);
            assert_eq!(
                f64::from(cfg.tracing.unwrap().sampling.unwrap().ratio.unwrap()),
                0.5
            );
            let sql = &cfg.sql_servers.unwrap()[0];
            assert_eq!(sql.host, "localhost:5433");
            assert!(sql.tls_config.as_ref().unwrap().disabled);
            let db = &sql.databases["orders"];
            assert_eq!(db.username, "app");
            assert_eq!(db.max_connections, Some(20));
        }
        assert_eq!(escape_literal("db-${USER:-name}"), "db-$${USER:-name}");
    }

    #[test]
    fn supplied_values_override_defaults_and_invalid_values_fail() {
        let config = r#"{"graceful_shutdown":{"total":"${TIMEOUT:-45}"}}"#;
        let cfg = parse(config, |_| Ok("0".into())).unwrap();
        assert_eq!(cfg.graceful_shutdown.unwrap().total, Some(0));
        let err = parse(config, |_| Ok("sensitive".into()))
            .unwrap_err()
            .to_string();
        assert!(err.contains("TIMEOUT must contain an integer"), "{err}");
        assert!(!err.contains("sensitive"));
    }

    #[test]
    fn defaults_cannot_inject_secrets_or_nested_references() {
        for mut cfg in [
            json!({"secrets":{"TOKEN":"${TOKEN:-sensitive}"}}),
            json!({"secrets":{"$env":"SECRETS","default":{}}}),
            json!({"sql_servers":[{"databases":{"users":{"password":{"$env":"PASS","default":"sensitive"}}}}]}),
            json!({"sql_servers":{"$env":"SERVERS","default":[{"databases":{"users":{"password":"sensitive"}}}]}}),
            json!({"metadata":{"app_id":"${ID:-${OTHER}}"}}),
            json!({"metadata":{"$env":"META","default":{"app_id":"${OTHER}"}}}),
            json!({"metadata":{"$env":"META","default":{"app_id":{"$env":"OTHER"}}}}),
            json!({"metadata":{"app_id":"${ENCORE_RUNTIME_CONFIG:-fallback}"}}),
            json!({"metadata":{"app_id":"${PASS:-fallback}"},"secrets":{"db":"${PASS}"}}),
        ] {
            let err = parse(&cfg.to_string(), |_| panic!("unexpected lookup"))
                .unwrap_err()
                .to_string();
            assert!(!err.contains("sensitive"), "{err}");
            assert!(inspect(&mut cfg).is_err(), "{cfg}");
        }
    }

    #[test]
    fn substitutes_once_and_only_in_infra_values() {
        let config = parse(
            r#"{
            "metadata": {"app_id": "$${ID}-${ID}-${ID}", "env_name": "${EMPTY}"},
            "hosted_services": "${SERVICES}",
            "graceful_shutdown": "${SHUTDOWN}",
            "app_configs": [{"name": "cfg", "value": {"$env": "UNKNOWN", "text": "${UNKNOWN}"}}],
            "service_discovery": {"${UNKNOWN}": {"base_url": "https://${ID}"}},
            "tracing": {"sampling": {"ratio": "${RATE}"}}
        }"#,
            |name| {
                Ok(match name {
                    "ID" => "${OTHER}",
                    "EMPTY" => "",
                    "SERVICES" => r#"["orders","${OTHER}"]"#,
                    "SHUTDOWN" => r#"{"total":45}"#,
                    "RATE" => "0.5",
                    _ => panic!("unexpected lookup: {name}"),
                }
                .into())
            },
        )
        .unwrap();
        let meta = config.metadata.unwrap();
        assert_eq!(meta.app_id.unwrap(), "${ID}-${OTHER}-${OTHER}");
        assert_eq!(meta.env_name.unwrap(), "");
        assert_eq!(config.hosted_services.unwrap(), ["orders", "${OTHER}"]);
        assert_eq!(config.graceful_shutdown.unwrap().total, Some(45));
        assert_eq!(
            config.app_configs.unwrap()[0].value,
            json!({"$env":"UNKNOWN","text":"${UNKNOWN}"})
        );
        assert_eq!(
            config.service_discovery.unwrap()["${UNKNOWN}"].base_url,
            "https://${OTHER}"
        );
        assert_eq!(
            f64::from(config.tracing.unwrap().sampling.unwrap().ratio.unwrap()),
            0.5
        );
    }

    #[test]
    fn ordinary_fields_cannot_copy_supervisor_credentials() {
        for (input, name) in [
            (json!("${ENCORE_RUNTIME_CONFIG}"), "ENCORE_RUNTIME_CONFIG"),
            (
                json!({"$env": "ENCORE_SERVICE_AUTH_KEY"}),
                "ENCORE_SERVICE_AUTH_KEY",
            ),
            (json!("prefix-${DB_PASSWORD}"), "DB_PASSWORD"),
            (json!({"$env": "SIGNING"}), "SIGNING"),
            (json!("${SERVICE_TOKEN}"), "SERVICE_TOKEN"),
            (json!("${PACKED}"), "PACKED"),
            (json!("${S3_KEY}"), "S3_KEY"),
        ] {
            let config = json!({
                "metadata": {"app_id": input},
                "sql_servers": [{"host": "db", "databases": {"orders": {
                    "username": "app", "password": {"$env":"DB_PASSWORD"}
                }}}],
                "services": {"orders":{"env":{"TOKEN":"${SERVICE_TOKEN}"}}},
                "secrets": "${PACKED}",
                "auth": [{"type":"key","id":1,"key":"${SIGNING}"}],
                "object_storage": [{"type":"${PROVIDER}", "region":"eu","secret_access_key":"${S3_KEY}"}]
            });
            let err = parse(&config.to_string(), |key| match key {
                "PROVIDER" => Ok("s3".into()),
                _ => panic!("read protected variable {key}"),
            })
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("metadata.app_id") && err.contains(name),
                "{err}"
            );
        }
    }

    #[test]
    fn runtime_config_cannot_be_forwarded_through_a_deferred_reference() {
        let config = r#"{"services":{"orders":{"env":{"TOKEN":"${ENCORE_RUNTIME_CONFIG}"}}}}"#;
        let err = parse(config, |_| panic!("unexpected lookup"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("services.orders.env.TOKEN") && err.contains("ENCORE_RUNTIME_CONFIG"),
            "{err}"
        );
    }

    #[test]
    fn signing_keys_stay_deferred_and_escaped_references_stay_literal() {
        let config = parse(
            r#"{
            "metadata": {"app_id":"$${ENCORE_RUNTIME_CONFIG}"},
            "auth": [{"type":"key","id":1,"key":{"$env":"ENCORE_SERVICE_AUTH_KEY"}}]
        }"#,
            |_| panic!("unexpected lookup"),
        )
        .unwrap();
        let config = serde_json::to_value(config).unwrap();
        assert_eq!(config["metadata"]["app_id"], "${ENCORE_RUNTIME_CONFIG}");
        assert_eq!(
            config["auth"][0]["key"],
            json!({"$env":"ENCORE_SERVICE_AUTH_KEY"})
        );
    }

    #[test]
    fn injected_json_cannot_request_another_credential() {
        let err = parse(r#"{"sql_servers":"${SERVERS}"}"#, |name| {
            assert_eq!(name, "SERVERS");
            Ok(r#"[{"host":"db","databases":{"orders":{"username":"user","password":{"$env":"OTHER"}}}}]"#.into())
        }).unwrap_err().to_string();
        assert!(
            err.contains("sql_servers") && err.contains("SERVERS"),
            "{err}"
        );
        assert!(!err.contains("OTHER"), "{err}");
    }

    #[test]
    fn deferred_and_literal_fields_stay_out_of_the_environment_lookup() {
        let config = parse(r#"{
            "logs":{"destinations":[{"type":"${TRANSPORT}", "endpoint":"https://example.com",
                "headers":{"private":"${PRIVATE}"}, "public_headers":{"visible":"${PUBLIC}"},
                "auth":{"type":"header","name":"authorization","value":"${TOKEN}"}
            }]},
            "services":{"users":{"env":{"TOKEN":"${TOKEN}", "LITERAL":"$${TOKEN}", "URL":"db:${secret:Db}"}}},
            "auth":[{"type":"key","id":1,"key":"${SIGNING}"}],
            "object_storage":[{"type":"s3","region":"eu","access_key_id":"${ACCESS}","secret_access_key":"${KEY}"}]
        }"#, |name| Ok(match name {
            "TRANSPORT" => "otlp_http",
            "ACCESS" => "id",
            _ => panic!("unexpected lookup: {name}"),
        }.into())).unwrap();
        let TelemetryDestination::OtlpHttp(receiver) =
            &config.logs.as_ref().unwrap().destinations[0]
        else {
            panic!("expected http")
        };
        assert_eq!(receiver.public_headers["visible"], "${PUBLIC}");
        assert!(matches!(&receiver.headers["private"], EnvString::EnvRef(r) if r.env == "PRIVATE"));
        let env = &config.services.as_ref().unwrap()["users"].env;
        assert!(matches!(&env["TOKEN"], EnvString::EnvRef(r) if r.env == "TOKEN"));
        assert_eq!(env["LITERAL"], EnvString::String("${TOKEN}".into()));
        assert_eq!(env["URL"], EnvString::String("db:${secret:Db}".into()));
        let written = serde_json::to_value(config).unwrap();
        assert_eq!(written["auth"][0]["key"], json!({"$env":"SIGNING"}));
        assert_eq!(written["object_storage"][0]["access_key_id"], "id");
        assert_eq!(
            written["object_storage"][0]["secret_access_key"],
            json!({"$env":"KEY"})
        );
        assert_eq!(
            written["logs"]["destinations"][0]["auth"]["value"],
            json!({"$env":"TOKEN"})
        );
    }

    #[test]
    fn invalid_redis_credentials_and_secret_maps_fail_startup() {
        let redis = parse(
            r#"{"redis":{"cache":{"host":"localhost","database_index":0,"auth":"${AUTH}"}}}"#,
            |_| Ok(r#"{"type":"acl"}"#.into()),
        )
        .unwrap();
        assert!(matches!(
            crate::infracfg::map_infra_to_runtime(redis),
            Err(crate::infracfg::MapError::RedisAuth(_))
        ));
        let secrets = parse(r#"{"secrets":"${SECRETS}"}"#, |_| panic!()).unwrap();
        let err = crate::infracfg::map_with_env(secrets, &|_| Ok("sensitive".into()))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("SECRETS") && !err.contains("sensitive"),
            "{err}"
        );
    }

    #[test]
    fn invalid_substitutions_report_the_field_and_name_without_the_value() {
        for (field, input, value) in [
            ("username", "${VAR}", None),
            ("auth_method", "${VAR}", Some("sensitive")),
            ("max_connections", "${VAR}", Some("sensitive")),
            ("max_connections", "${VAR}", Some("9999999999")),
            ("max_connections", "1${VAR}", None),
            ("password", "prefix-${VAR}", None),
        ] {
            let config = json!({"sql_servers":[{"host":"db","databases":{"orders":{
                "username":"user","password":"pass", (field):input
            }}}]});
            let err = parse(&config.to_string(), |_| {
                value.map(String::from).ok_or(VarError::NotPresent)
            })
            .unwrap_err()
            .to_string();
            assert!(
                err.contains(&format!("sql_servers[0].databases.orders.{field}")),
                "{err}"
            );
            assert!(err.contains("VAR"), "{err}");
            assert!(
                !err.contains("sensitive") && !err.contains("9999999999"),
                "{err}"
            );
        }
        assert!(
            parse(
                r#"{"log_config":{"$env":"NAME","extra":true}}"#,
                |_| panic!()
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod inspect_tests {
    use super::*;

    #[test]
    fn preflight_checks_syntax_without_reading_credentials() {
        let mut config = json!({
            "services":{"users":{"env":{"URL":"db:${secret:Db}", "ID":"$${LITERAL}"}}},
            "app_configs":[{"name":"cfg","value":{"$env":"APP_PAYLOAD"}}],
            "secrets":"${SECRETS}", "auth":[{"type":"key","id":1,"key":"${ENCORE_SERVICE_AUTH_KEY}"}],
            "metadata":{"app_id":"${ID}"}
        });
        let inputs = inspect(&mut config).unwrap();
        assert_eq!(inputs.len(), 3);
        assert!(inputs.iter().any(|i| i.name == "ID" && !i.secret));
        assert!(inputs.iter().any(|i| i.name == "SECRETS" && i.secret));
        for value in [
            json!("${}"),
            json!("bad-${UNFINISHED"),
            json!({"$env":"bad name"}),
            json!("${ENCORE_RUNTIME_CONFIG}"),
        ] {
            assert!(inspect(&mut json!({"log_config":value})).is_err());
        }
        assert!(inspect(&mut json!({"secrets":{"db":"${KEY}"},"log_config":"${KEY}"})).is_err());
    }

    #[test]
    fn unresolved_provider_still_reports_its_credentials() {
        let mut config = json!({"object_storage":[{
            "type":"${PROVIDER}", "region":"us-east-1", "secret_access_key":"${S3_KEY}", "buckets":{}
        }]});
        let inputs = inspect(&mut config).unwrap();
        assert!(
            inputs
                .iter()
                .any(|i| i.name == "PROVIDER" && i.accepts("s3"))
        );
        assert!(inputs.iter().any(|i| i.name == "S3_KEY" && i.secret));
    }

    #[test]
    fn pool_limits_are_checked_again_after_resolution() {
        let cfg = json!({"sql_servers":[{"host":"db","databases":{"users":{
            "username":"user","password":"${PASS}","min_connections":4,"max_connections":"${POOL}"
        }}}]});
        inspect(&mut cfg.clone()).unwrap();
        assert!(parse(&cfg.to_string(), |_| Ok("5".into())).is_ok());
        assert!(parse(&cfg.to_string(), |_| Ok("3".into())).is_err());
    }
}
