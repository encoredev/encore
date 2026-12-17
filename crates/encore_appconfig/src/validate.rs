//! Whether a value satisfies its schema.
//!
//! Understands the subset of JSON Schema [`crate::schema`] renders:
//! `type`, `const`, `enum`, `minimum`/`maximum` (and their exclusive forms),
//! `minLength`/`maxLength`/`pattern`, `items`/`minItems`/`maxItems`/
//! `uniqueItems`, `properties`/`required`/`additionalProperties`, `anyOf`,
//! `oneOf`, `$ref` into `$defs`, and Encore's `x-encore-secret`. Other keywords
//! are ignored.
//!
//! One deliberate difference from JSON Schema: `"type": "integer"` accepts
//! only numbers written as integers. JSON Schema accepts `1.0`; serde does not
//! deserialize it into an integer type, and the decoder is what a value has to
//! satisfy.
//!
//! Every reason a value fails is reported, each at the JSON pointer it is
//! about, so a file can point at the line.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Mutex;

use regex::Regex;
use serde_json::{Map, Value};

use crate::pointer;
use crate::schema::{FORMAT_KEYWORD, SECRET_KEYWORD};

/// How much of the schema a value must satisfy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The whole value of a config: everything the schema says.
    Full,
    /// One layer of a config's value, which later layers are merged onto
    /// (RFC 7396). It may leave out required properties, and `null` deletes
    /// what is below it rather than being a value. Inside an array — which a
    /// layer replaces whole — the elements are checked in full.
    Layer,
}

/// One reason a value does not satisfy its schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    /// Where in the value: a JSON pointer, empty for the value itself.
    pub pointer: String,
    pub message: String,
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.pointer.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", pointer::display(&self.pointer), self.message)
        }
    }
}

/// Every reason `value` does not satisfy `schema`, which is a JSON Schema as
/// [`crate::schema::Document::to_json`] renders one. Empty when it does.
pub fn validate(schema: &Value, value: &Value, mode: Mode) -> Vec<ValidationError> {
    PatternCache::default().validate(schema, value, mode)
}

/// Compiled patterns for a fixed set of schemas, such as a request decoder's.
/// Only patterns reached during validation are compiled. Keep this cache with
/// the schemas so their patterns are released together.
#[derive(Debug, Default)]
pub struct PatternCache {
    compiled: Mutex<HashMap<String, Option<Regex>>>,
}

impl PatternCache {
    /// Like [`validate`], reusing compiled patterns across calls.
    pub fn validate(&self, schema: &Value, value: &Value, mode: Mode) -> Vec<ValidationError> {
        self.validate_with_fallbacks(schema, value, mode, &[])
    }

    /// When an `anyOf` accepts a literal or a reference, explain a failed
    /// match using the literal's schema. Fallback refs still participate in
    /// validation, just like the null branch of a nullable field.
    pub fn validate_with_fallbacks(
        &self,
        schema: &Value,
        value: &Value,
        mode: Mode,
        fallback_refs: &[&str],
    ) -> Vec<ValidationError> {
        let mut v = self.validator(schema, fallback_refs);
        v.check(schema, value, "", mode == Mode::Layer);
        v.errors
    }

    /// Validate one resolved field. Its schema can refer to definitions
    /// anywhere in the original document. Never return the input in an error.
    pub fn matches_field(&self, root: &Value, schema: &Value, value: &Value) -> bool {
        let mut v = self.validator(root, &[]);
        v.match_only = true;
        v.check(schema, value, "", false);
        v.errors.is_empty()
    }

    fn validator<'a>(&'a self, root: &'a Value, fallback_refs: &'a [&'a str]) -> Validator<'a> {
        Validator {
            root,
            fallback_refs,
            errors: Vec::new(),
            patterns: self,
            enums: HashMap::new(),
            depth: 0,
            match_only: false,
        }
    }

    fn matches(&self, pattern: &str, value: &str) -> Option<bool> {
        let mut compiled = self.compiled.lock().unwrap();
        let re = match compiled.get(pattern) {
            Some(re) => re,
            None => compiled
                .entry(pattern.to_owned())
                .or_insert_with(|| Regex::new(pattern).ok()),
        };
        re.as_ref().map(|re| re.is_match(value))
    }
}

/// How deep `$ref`s may nest before a schema is taken to refer to itself
/// without end. A value that deep is not a config anyone writes.
const MAX_DEPTH: u32 = 128;

struct Validator<'a> {
    root: &'a Value,
    fallback_refs: &'a [&'a str],
    errors: Vec<ValidationError>,
    patterns: &'a PatternCache,
    // Key by the option list's identity, never by hashing the whole list.
    // The schema is borrowed and immutable for this validation only.
    enums: HashMap<*const Value, EnumLookup<'a>>,
    depth: u32,
    // A union branch whose errors will be discarded can fail early.
    match_only: bool,
}

#[derive(Default)]
struct EnumLookup<'a> {
    comparisons: usize,
    index: Option<HashSet<&'a Value>>,
}

impl<'a> Validator<'a> {
    fn enum_contains(&mut self, options: &'a [Value], value: &Value) -> bool {
        if options.len() < 64 {
            return options.contains(value);
        }

        // Repeated fields (especially array items) can use the same large
        // enum thousands of times. Leave single reads and early matches
        // cheap until scans have cost several passes over the options.
        let lookup = self.enums.entry(options.as_ptr()).or_default();
        if lookup.comparisons < 8 * options.len() {
            let found = options.iter().position(|v| v == value);
            lookup.comparisons += found.map_or(options.len(), |i| i + 1);
            return found.is_some();
        }
        lookup
            .index
            .get_or_insert_with(|| options.iter().collect())
            .contains(value)
    }

    fn error(&mut self, pointer: &str, message: impl Into<String>) {
        self.errors.push(ValidationError {
            pointer: pointer.to_string(),
            message: message.into(),
        });
    }

    /// Collect a branch's errors separately. When only a match matters,
    /// the first error is enough to rule the branch out.
    fn trial(
        &mut self,
        schema: &'a Value,
        value: &Value,
        at: &str,
        partial: bool,
        match_only: bool,
    ) -> Vec<ValidationError> {
        let previous = std::mem::replace(&mut self.match_only, match_only);
        let saved = std::mem::take(&mut self.errors);
        self.check(schema, value, at, partial);
        self.match_only = previous;
        std::mem::replace(&mut self.errors, saved)
    }

    /// A match-only trial keeps its own errors. Once one check fails, the
    /// remaining members cannot make the branch match.
    fn branch_failed(&self) -> bool {
        self.match_only && !self.errors.is_empty()
    }

    fn resolve(&self, reference: &str) -> Option<&'a Value> {
        let path = reference.strip_prefix('#')?;
        let mut node = self.root;
        for token in pointer::tokens(path) {
            node = node.get(token.as_str())?;
        }
        Some(node)
    }

    fn check(&mut self, schema: &'a Value, value: &Value, at: &str, partial: bool) {
        let schema = match schema {
            Value::Bool(true) => return,
            Value::Bool(false) => {
                self.error(at, "is not allowed here");
                return;
            }
            Value::Object(schema) => schema,
            // Not a schema; the parser never renders one.
            _ => return,
        };

        if let Some(secret) = schema.get(SECRET_KEYWORD) {
            let name = secret.as_str().unwrap_or("?");
            self.error(
                at,
                format!(
                    "comes from secret `{name}` and cannot be set in config; run `encore secret set {name}` instead"
                ),
            );
            return;
        }

        // In a layer, `null` deletes whatever the layers below set.
        if partial && value.is_null() {
            return;
        }

        if let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
            if self.depth >= MAX_DEPTH {
                self.error(at, "is nested too deeply");
                return;
            }
            match self.resolve(reference) {
                Some(target) => {
                    self.depth += 1;
                    self.check(target, value, at, partial);
                    self.depth -= 1;
                }
                None => self.error(at, format!("schema references undefined `{reference}`")),
            }
        }

        if let Some(Value::Array(branches)) = schema.get("anyOf") {
            self.any_of(branches, value, at, partial);
        }
        if let Some(Value::Array(branches)) = schema.get("oneOf") {
            self.one_of(branches, value, at, partial);
        }

        if let Some(ty) = schema.get("type")
            && !type_matches(ty, value)
        {
            self.error(
                at,
                format!("expected {}, found {}", expected(ty), found(value)),
            );
            return;
        }

        if let Some(c) = schema.get("const")
            && c != value
        {
            self.error(at, format!("must be {}", show(c)));
            return;
        }
        if let Some(Value::Array(options)) = schema.get("enum")
            && !self.enum_contains(options, value)
        {
            // The caller discards trial diagnostics. Avoid serializing every
            // option for each rejected value in an array of unions.
            if self.match_only {
                self.error(at, "not an allowed enum value");
            } else {
                self.error(at, format!("must be one of {}", list(options)));
            }
            return;
        }

        match value {
            Value::Number(_) => self.number(schema, value, at),
            Value::String(s) => self.string(schema, s, at),
            Value::Array(items) => self.array(schema, items, at),
            Value::Object(members) => self.object(schema, members, at, partial),
            _ => {}
        }
    }

    fn any_of(&mut self, branches: &'a [Value], value: &Value, at: &str, partial: bool) {
        // A generated nullable field puts T before {"type": "null"}. For
        // null, avoid building diagnostics for T (possibly a whole enum)
        // that the null branch will discard. Extra keywords can reject null.
        if value.is_null()
            && let [_, Value::Object(last)] = branches
            && last.len() == 1
            && last.get("type").is_some_and(|t| t == "null")
        {
            return;
        }

        // A single primary branch (e.g. T in T | null) explains a failure.
        let mut primary = branches.iter().enumerate().filter(|(_, b)| {
            b["type"] != "null"
                && !b["$ref"]
                    .as_str()
                    .is_some_and(|r| self.fallback_refs.contains(&r))
        });
        let explain = match (primary.next(), primary.next()) {
            (Some((i, _)), None) => Some(i),
            _ => None,
        };
        let mut failure = None;
        for (i, branch) in branches.iter().enumerate() {
            if explain.is_none()
                && !partial
                && let Value::Object(members) = value
                && self.conflicting_tag(branch, members)
            {
                continue;
            }
            let errors = self.trial(branch, value, at, partial, explain.is_none());
            if errors.is_empty() {
                return;
            }
            if explain == Some(i) {
                failure = Some(errors);
            }
        }
        match failure {
            Some(errors) => self.errors.extend(errors),
            None => self.error(at, "does not match any allowed type"),
        }
    }

    /// A literal property can rule out an object branch before we descend
    /// into its children. For recursive unions, several branches can share
    /// the same child schema, repeating the whole traversal at each level.
    fn conflicting_tag(&self, branch: &Value, members: &Map<String, Value>) -> bool {
        let branch = match branch.get("$ref").and_then(Value::as_str) {
            Some(r) => self.resolve(r).unwrap_or(branch),
            None => branch,
        };
        let Some(properties) = branch.get("properties").and_then(Value::as_object) else {
            return false;
        };
        properties.iter().any(|(name, schema)| {
            schema
                .get("const")
                .is_some_and(|tag| members.get(name).is_some_and(|v| v != tag))
        })
    }

    fn one_of(&mut self, branches: &'a [Value], value: &Value, at: &str, partial: bool) {
        let resolved: Vec<&Value> = branches
            .iter()
            .map(|b| match b.get("$ref").and_then(Value::as_str) {
                Some(r) => self.resolve(r).unwrap_or(b),
                None => b,
            })
            .collect();

        // An internally or adjacently tagged enum: every branch is an object
        // whose tag property is a constant. The tag picks the branch.
        if let Some(tag) = discriminator(&resolved)
            && let Value::Object(members) = value
        {
            match members.get(&tag) {
                Some(t) => {
                    let branch = resolved.iter().zip(branches).find(|(r, _)| {
                        r.pointer(&format!("/properties/{}/const", escape(&tag))) == Some(t)
                    });
                    match branch {
                        Some((_, b)) => self.check(b, value, at, partial),
                        None => {
                            let tags: Vec<Value> = resolved
                                .iter()
                                .filter_map(|r| {
                                    r.pointer(&format!("/properties/{}/const", escape(&tag)))
                                        .cloned()
                                })
                                .collect();
                            self.error(
                                &pointer::push(at, &tag),
                                format!("must be one of {}", list(&tags)),
                            );
                        }
                    }
                    return;
                }
                None if !partial => {
                    self.error(
                        &pointer::push(at, &tag),
                        "is required to identify the variant",
                    );
                    return;
                }
                None => {}
            }
        }

        let mut passing = 0;
        let mut failures = Vec::new();
        for branch in branches {
            let errors = self.trial(branch, value, at, partial, false);
            if errors.is_empty() {
                passing += 1;
            } else {
                failures.push((branch, errors));
            }
        }
        match passing {
            1 => {}
            0 => self.explain_one_of(&resolved, failures, value, at),
            _ if partial => {}
            _ => self.error(at, "matches more than one variant"),
        }
    }

    /// Why a value matches no branch of an externally tagged enum: as a
    /// string, which unit variants there are; as a one-key object, what is
    /// wrong with that variant.
    fn explain_one_of(
        &mut self,
        resolved: &[&Value],
        failures: Vec<(&Value, Vec<ValidationError>)>,
        value: &Value,
        at: &str,
    ) {
        if let Value::Object(members) = value
            && members.len() == 1
        {
            let key = members.keys().next().expect("one member");
            let branch = resolved
                .iter()
                .zip(&failures)
                .find(|(r, _)| r.get("properties").and_then(|p| p.get(key)).is_some());
            if let Some((_, (_, errors))) = branch {
                self.errors.extend(errors.iter().cloned());
                return;
            }
        }
        let names: Vec<Value> = resolved
            .iter()
            .flat_map(|r| {
                let mut names = Vec::new();
                if let Some(c) = r.get("const") {
                    names.push(c.clone());
                }
                if let Some(Value::Array(e)) = r.get("enum") {
                    names.extend(e.iter().cloned());
                }
                if let Some(Value::Object(p)) = r.get("properties")
                    && p.len() == 1
                    && r.get("required").is_some()
                {
                    names.extend(p.keys().map(|k| Value::String(k.clone())));
                }
                names
            })
            .collect();
        if names.is_empty() {
            self.error(at, "does not match any variant");
        } else {
            self.error(at, format!("must be one of {}", list(&names)));
        }
    }

    fn number(&mut self, schema: &Map<String, Value>, value: &Value, at: &str) {
        let bound = |key: &str| schema.get(key).filter(|b| b.is_number());
        if let Some(min) = bound("minimum")
            && compare(value, min) == Some(std::cmp::Ordering::Less)
        {
            self.error(at, format!("must be at least {min}"));
        }
        if let Some(max) = bound("maximum")
            && compare(value, max) == Some(std::cmp::Ordering::Greater)
        {
            self.error(at, format!("must be at most {max}"));
        }
        if let Some(min) = bound("exclusiveMinimum")
            && compare(value, min) != Some(std::cmp::Ordering::Greater)
        {
            self.error(at, format!("must be greater than {min}"));
        }
        if let Some(max) = bound("exclusiveMaximum")
            && compare(value, max) != Some(std::cmp::Ordering::Less)
        {
            self.error(at, format!("must be less than {max}"));
        }
    }

    fn string(&mut self, schema: &Map<String, Value>, s: &str, at: &str) {
        let len = s.chars().count() as u64;
        if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
            && len < min
        {
            self.error(
                at,
                format!("must be at least {min} {} long", plural(min, "character")),
            );
        }
        if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
            && len > max
        {
            self.error(
                at,
                format!("must be at most {max} {} long", plural(max, "character")),
            );
        }
        if let Some(pattern) = schema.get("pattern").and_then(Value::as_str) {
            match self.patterns.matches(pattern, s) {
                Some(true) => {}
                Some(false) => {
                    let message = match schema.get(FORMAT_KEYWORD).and_then(Value::as_str) {
                        Some("duration") => {
                            "must be a duration such as \"30s\", \"250ms\", or \"1h30m\""
                                .to_string()
                        }
                        _ => format!("must match the pattern `{pattern}`"),
                    };
                    self.error(at, message);
                }
                None => self.error(
                    at,
                    format!("schema pattern `{pattern}` is not a valid regular expression"),
                ),
            }
        }
        if schema.get(FORMAT_KEYWORD).and_then(Value::as_str) == Some("duration") {
            // A duration no SDK can hold would pass here and fail where the
            // service reads it.
            if duration_nanos(s).is_some_and(|n| n > MAX_DURATION_NANOS) {
                self.error(
                    at,
                    format!(
                        "must be at most {MAX_DURATION} (about 292 years), the maximum duration \
                         supported across Encore SDKs"
                    ),
                );
            }
        }
    }

    fn array(&mut self, schema: &'a Map<String, Value>, items: &[Value], at: &str) {
        let len = items.len() as u64;
        if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
            && len < min
        {
            self.error(
                at,
                format!("must have at least {min} {}", plural(min, "item")),
            );
        }
        if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
            && len > max
        {
            self.error(
                at,
                format!("must have at most {max} {}", plural(max, "item")),
            );
        }
        if self.branch_failed() {
            return;
        }
        if schema.get("uniqueItems") == Some(&Value::Bool(true)) {
            // Scanning a short prefix saves allocating a set for small arrays.
            // For larger ones, borrow the values and check each only once.
            let mut seen = (items.len() >= 16).then(|| HashSet::with_capacity(items.len()));
            for (i, item) in items.iter().enumerate() {
                let duplicate = match &mut seen {
                    Some(seen) => !seen.insert(item),
                    None => items[..i].contains(item),
                };
                if duplicate {
                    self.error(&pointer::push_index(at, i), "duplicates an earlier item");
                    if self.match_only {
                        return;
                    }
                }
            }
        }
        if let Some(item_schema) = schema.get("items") {
            // A layer replaces an array whole, so its items are complete.
            for (i, item) in items.iter().enumerate() {
                self.check(item_schema, item, &pointer::push_index(at, i), false);
                if self.branch_failed() {
                    return;
                }
            }
        }
    }

    fn object(
        &mut self,
        schema: &'a Map<String, Value>,
        members: &Map<String, Value>,
        at: &str,
        partial: bool,
    ) {
        // A recursive union can share children across several branches.
        // Rule out a branch missing a required field before descending into
        // those children, but preserve error order when reporting details.
        let mut missing = schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|name| !members.contains_key(*name));
        if !partial
            && self.match_only
            && let Some(name) = missing.next()
        {
            self.error(&pointer::push(at, name), "is required");
            return;
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        let additional = schema.get("additionalProperties");
        for (key, member) in members {
            if self.branch_failed() {
                return;
            }
            let here = pointer::push(at, key);
            if let Some(prop) = properties.and_then(|p| p.get(key)) {
                self.check(prop, member, &here, partial);
                continue;
            }
            match additional {
                Some(Value::Bool(false)) => {
                    let known: Vec<&str> = properties
                        .map(|p| p.keys().map(String::as_str).collect())
                        .unwrap_or_default();
                    self.error(&here, unknown_field(key, &known));
                }
                Some(extra @ Value::Object(_)) => self.check(extra, member, &here, partial),
                _ => {}
            }
        }
        if !partial {
            for name in missing {
                self.error(&pointer::push(at, name), "is required");
            }
        }
    }
}

/// The property every branch of a `oneOf` holds a constant in, if there is one.
fn discriminator(branches: &[&Value]) -> Option<String> {
    let first = branches.first()?.get("properties")?.as_object()?;
    first
        .iter()
        .filter(|(_, s)| s.get("const").is_some())
        .map(|(name, _)| name)
        .find(|name| {
            branches.iter().all(|b| {
                b.get("properties")
                    .and_then(|p| p.get(name.as_str()))
                    .and_then(|s| s.get("const"))
                    .is_some()
            })
        })
        .cloned()
}

fn escape(token: &str) -> String {
    token.replace('~', "~0").replace('/', "~1")
}

fn type_matches(ty: &Value, value: &Value) -> bool {
    match ty {
        Value::String(t) => type_is(t, value),
        Value::Array(ts) => ts
            .iter()
            .filter_map(Value::as_str)
            .any(|t| type_is(t, value)),
        _ => true,
    }
}

fn type_is(ty: &str, value: &Value) -> bool {
    match ty {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => false,
    }
}

fn expected(ty: &Value) -> String {
    let one = |t: &str| match t {
        "null" => "null",
        "boolean" => "a boolean",
        "integer" => "an integer",
        "number" => "a number",
        "string" => "a string",
        "array" => "an array",
        "object" => "a table of fields",
        _ => "a value of another type",
    };
    match ty {
        Value::String(t) => one(t).to_string(),
        Value::Array(ts) => ts
            .iter()
            .filter_map(Value::as_str)
            .map(one)
            .collect::<Vec<_>>()
            .join(" or "),
        _ => "a value of another type".to_string(),
    }
}

fn found(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(_) => "a string".to_string(),
        Value::Array(_) => "an array".to_string(),
        Value::Object(_) => "a table of fields".to_string(),
    }
}

fn show(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

fn list(values: &[Value]) -> String {
    values.iter().map(show).collect::<Vec<_>>().join(", ")
}

fn plural(n: u64, word: &str) -> String {
    if n == 1 {
        word.to_string()
    } else {
        format!("{word}s")
    }
}

/// The longest duration every SDK holds: Go's `time.Duration` is int64
/// nanoseconds, the smallest range of them.
const MAX_DURATION_NANOS: u128 = i64::MAX as u128;

/// [`MAX_DURATION_NANOS`] as a config writes it.
const MAX_DURATION: &str = "2562047h47m16.854775807s";

/// The nanoseconds a duration string holds, if it is one: as the SDKs read it,
/// dropping precision past the nanosecond in each term. A duration too long for
/// a `u128` saturates; anything past [`MAX_DURATION_NANOS`] is too long anyway.
fn duration_nanos(s: &str) -> Option<u128> {
    const UNITS: [(&str, u128); 7] = [
        ("ns", 1),
        ("us", 1_000),
        ("µs", 1_000),
        ("ms", 1_000_000),
        ("s", 1_000_000_000),
        ("m", 60_000_000_000),
        ("h", 3_600_000_000_000),
    ];
    let digits = |s: &str| s.bytes().take_while(u8::is_ascii_digit).count();
    let mut rest = s;
    let mut nanos: u128 = 0;
    while !rest.is_empty() {
        let len = digits(rest);
        if len == 0 {
            return None;
        }
        // Only digits, so a failure is an overflow.
        let whole: u128 = rest[..len].parse().unwrap_or(u128::MAX);
        rest = &rest[len..];
        let mut fraction = "";
        if let Some(after) = rest.strip_prefix('.') {
            let len = digits(after);
            if len == 0 {
                return None;
            }
            fraction = &after[..len];
            rest = &after[len..];
        }
        // The longest unit that matches: `ms` before `m`.
        let (unit, scale) = UNITS
            .iter()
            .filter(|(u, _)| rest.starts_with(u))
            .max_by_key(|(u, _)| u.len())?;
        rest = &rest[unit.len()..];
        let mut part = whole.saturating_mul(*scale);
        if !fraction.is_empty() {
            // 24 digits are past the nanosecond of an hour, and keep the
            // product within a u128.
            let fraction = &fraction[..fraction.len().min(24)];
            let numerator: u128 = fraction.parse().ok()?;
            let denominator = 10u128.pow(fraction.len() as u32);
            part = part.saturating_add(numerator * scale / denominator);
        }
        nanos = nanos.saturating_add(part);
    }
    Some(nanos)
}

/// Orders two JSON numbers: exactly when both are integers, as floats
/// otherwise.
fn compare(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    let int = |v: &Value| {
        v.as_i64()
            .map(i128::from)
            .or_else(|| v.as_u64().map(i128::from))
    };
    match (int(a), int(b)) {
        (Some(a), Some(b)) => Some(a.cmp(&b)),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// What to say about a key the schema doesn't have: the closest one it does,
/// when a typo is the likely story.
fn unknown_field(key: &str, known: &[&str]) -> String {
    let closest = known
        .iter()
        .map(|k| (edit_distance(&key.to_lowercase(), &k.to_lowercase()), *k))
        .filter(|(d, k)| *d <= 2.max(k.len() / 3))
        .min();
    match (closest, known) {
        (Some((_, k)), _) => format!("is not a field here; did you mean `{k}`?"),
        (None, []) => "is not a field here; this takes no fields".to_string(),
        (None, known) => format!(
            "is not a field here; the fields are {}",
            known
                .iter()
                .map(|k| format!("`{k}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::schema::{Document, Property, Schema};

    fn checkout() -> Value {
        Document {
            root: Schema::Object(vec![
                Property::new(
                    "max_items",
                    Schema::Integer {
                        min: Some(1),
                        max: Some(500),
                    },
                    true,
                ),
                Property::new("currencies", Schema::array(Schema::string()), false),
                Property::new(
                    "promo",
                    Schema::Nullable(Box::new(Schema::Ref("Promo".into()))),
                    false,
                ),
                Property::new(
                    "timeout",
                    Schema::String {
                        min_len: None,
                        max_len: None,
                        pattern: None,
                        format: Some(crate::schema::StringFormat::Duration),
                    },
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
            defs: [(
                "Promo".to_string(),
                Schema::Object(vec![
                    Property::new("code", Schema::string(), true),
                    Property::new("discount", Schema::integer(), true),
                ]),
            )]
            .into(),
            description: None,
        }
        .to_json()
    }

    fn messages(errors: &[ValidationError]) -> Vec<String> {
        errors.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn unique_items_reports_each_repeat_in_input_order() {
        let schema = json!({"properties": {"ids": {"uniqueItems": true}}});
        // Exercise both the prefix scan and the set with the same duplicates.
        for padding in [0, 32] {
            let mut ids = vec![
                json!({"a": 1, "b": [true]}),
                json!(null),
                json!(1),
                json!(1.0),
            ];
            ids.extend((0..padding).map(|i| json!(i.to_string())));
            ids.extend([json!(null), json!({"b": [true], "a": 1}), json!(null)]);
            let value = json!({"ids": ids});
            let expected: Vec<_> = (4..7)
                .map(|i| ValidationError {
                    pointer: format!("/ids/{}", i + padding),
                    message: "duplicates an earlier item".into(),
                })
                .collect();
            for mode in [Mode::Full, Mode::Layer] {
                assert_eq!(validate(&schema, &value, mode), expected);
            }
        }
    }

    #[test]
    fn large_enums_keep_their_own_values_and_error_order() {
        let options: Vec<_> = (0..128).map(|i| json!(i)).collect();
        let other: Vec<_> = (128..256).map(|i| json!(i)).collect();
        let schema = json!({
            "$defs": {"code": {"enum": options}},
            "items": {"properties": {
                "a": {"$ref": "#/$defs/code"},
                "b": {"enum": other},
            }}
        });
        // Reach both indexes, then check an early match and a value that
        // belongs only to the other field.
        let mut rows = vec![json!({"a": 127, "b": 255}); 32];
        rows.push(json!({"a": 0, "b": 128}));
        rows.push(json!({"a": 255, "b": 127}));
        let expected = [
            ValidationError {
                pointer: "/33/a".into(),
                message: format!("must be one of {}", list(&options)),
            },
            ValidationError {
                pointer: "/33/b".into(),
                message: format!("must be one of {}", list(&other)),
            },
        ];
        for mode in [Mode::Full, Mode::Layer] {
            assert_eq!(
                validate(&schema, &Value::Array(rows.clone()), mode),
                expected
            );
        }
    }

    #[test]
    fn indexed_enum_uses_json_equality() {
        let mut options: Vec<_> = (0..128).map(|i| json!(i.to_string())).collect();
        options.extend([json!(1), json!(null), json!({"a": 1, "b": [true]})]);
        let schema = json!({"items": {"enum": options}});
        let mut values = vec![json!(null); 32];
        values.extend([json!({"b": [true], "a": 1}), json!(1), json!(1.0)]);
        let errors = validate(&schema, &Value::Array(values), Mode::Full);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].pointer, "/34");
    }

    #[test]
    fn fallback_refs_preserve_literal_diagnostics_without_changing_acceptance() {
        let schema = json!({
            "anyOf": [{"type":"integer"}, {"$ref":"#/$defs/ref"}],
            "$defs": {"ref": {"type":"string", "pattern":"^@"}}
        });
        let patterns = PatternCache::default();
        let check =
            |value| patterns.validate_with_fallbacks(&schema, &value, Mode::Full, &["#/$defs/ref"]);
        assert!(check(json!(10)).is_empty());
        assert!(check(json!("@PORT")).is_empty());
        assert_eq!(
            messages(&check(json!("ten"))),
            ["expected an integer, found a string"]
        );
        assert_eq!(
            messages(&validate(&schema, &json!("ten"), Mode::Full)),
            ["does not match any allowed type"]
        );
    }

    #[test]
    fn any_of_skips_children_of_branches_with_conflicting_tags() {
        let schema = json!({
            "anyOf": [{"$ref": "#/$defs/a"}, {"properties": {
                "kind": {"const": "b"}, "data": {"pattern": "^b"}
            }}],
            "$defs": {"a": {"properties": {
                "kind": {"const": "a"}, "data": {"pattern": "^a"}
            }}}
        });
        let mut patterns = PatternCache::default();
        let value = json!({"kind": "b", "data": "blue"});
        assert!(patterns.validate(&schema, &value, Mode::Full).is_empty());
        // Compiling a pattern tells us whether its branch was visited.
        let compiled = patterns.compiled.get_mut().unwrap();
        assert!(!compiled.contains_key("^a"));
        assert!(compiled.contains_key("^b"));

        // The tag alone cannot accept a branch. Its other fields must pass.
        let invalid = json!({"kind": "a", "data": "blue"});
        assert_eq!(
            messages(&validate(&schema, &invalid, Mode::Full)),
            ["does not match any allowed type"]
        );
    }

    #[test]
    fn any_of_skips_children_when_a_required_field_is_missing() {
        let schema = json!({
            "anyOf": [{"$ref": "#/$defs/link"}, {
                "properties": {"label": {"pattern": "^B"}}, "required": ["title"]
            }],
            "$defs": {"link": {
                "properties": {"label": {"pattern": "^A"}}, "required": ["url"]
            }}
        });
        let mut patterns = PatternCache::default();
        let value = json!({"title": "section", "label": "Books"});
        assert!(patterns.validate(&schema, &value, Mode::Full).is_empty());
        // The rejected branch should never visit label.
        let compiled = patterns.compiled.get_mut().unwrap();
        assert!(!compiled.contains_key("^A"));
        assert!(compiled.contains_key("^B"));

        // A layer can supply the missing field later.
        let layer = json!({"label": "Articles"});
        assert!(validate(&schema, &layer, Mode::Layer).is_empty());
        assert_eq!(
            messages(&validate(&schema, &layer, Mode::Full)),
            ["does not match any allowed type"]
        );
    }

    #[test]
    fn any_of_stops_checking_a_failed_collection_branch() {
        let item = json!({"type": "string", "pattern": "^unused"});
        for (branch, value) in [
            (json!({"items": item}), json!([1, "later"])),
            (
                json!({"additionalProperties": item}),
                json!({"a": 1, "b": "later"}),
            ),
            (json!({"maxItems": 1, "items": item}), json!(["a", "b"])),
            (
                json!({"uniqueItems": true, "items": item}),
                json!(["a", "a"]),
            ),
        ] {
            let schema = json!({"anyOf": [branch, {"type": "boolean"}]});
            let mut patterns = PatternCache::default();
            let errors = patterns.validate(&schema, &value, Mode::Full);
            assert_eq!(messages(&errors), ["does not match any allowed type"]);
            // Reaching a later string would have compiled the pattern.
            assert!(patterns.compiled.get_mut().unwrap().is_empty());
        }
    }

    #[test]
    fn nullable_enum_skips_the_enum_for_null() {
        let options: Vec<_> = (0..128).collect();
        let schema = json!({
            "$defs": {"code": {"enum": options}},
            "items": {"anyOf": [{"$ref": "#/$defs/code"}, {"type": "null"}]}
        });
        let patterns = PatternCache::default();
        let mut v = patterns.validator(&schema, &[]);
        v.check(&schema, &json!([null, null]), "", false);
        assert!(v.errors.is_empty());
        // Visiting the large enum would have started tracking comparisons.
        assert!(v.enums.is_empty());
    }

    #[test]
    fn null_must_still_satisfy_other_constraints() {
        let constrained = json!({"anyOf": [
            {"type": "string"}, {"type": "null", "enum": [false]}
        ]});
        let sibling = json!({"anyOf": [{"type": "string"}, {"type": "null"}], "const": true});
        for schema in [constrained, sibling] {
            assert!(!validate(&schema, &Value::Null, Mode::Full).is_empty());
        }
    }

    #[test]
    fn enum_trials_keep_detailed_errors_when_they_are_reported() {
        let schema = json!({"properties": {
            "codes": {"items": {"anyOf": [{"enum": ["A", "B"]}, {"type": "number"}]}},
            "other": {"anyOf": [{"enum": ["A", "B"]}, {"type": "null"}]}
        }});
        let value = json!({"codes": [1, "A", "bad", 2], "other": "bad"});
        let errors = validate(&schema, &value, Mode::Full);
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].pointer, "/codes/2");
        assert_eq!(errors[0].message, "does not match any allowed type");
        assert_eq!(errors[1].pointer, "/other");
        assert_eq!(errors[1].message, r#"must be one of "A", "B""#);
    }

    #[test]
    fn nullable_collections_keep_all_item_errors() {
        let schema = json!({"anyOf": [
            {"type": "null"},
            {"type": "array", "items": {"type": "string"}}
        ]});
        let errors = validate(&schema, &json!([1, 2]), Mode::Full);
        assert_eq!(errors.len(), 2);
        assert_eq!(errors[0].pointer, "/0");
        assert_eq!(errors[1].pointer, "/1");
    }

    #[test]
    fn any_of_restores_full_diagnostics_after_a_trial() {
        let schema = json!({
            "properties": {
                "choice": {"anyOf": [{"type": "boolean"}, {"type": "string"}]},
                "details": {"properties": {"active": {"const": true}}, "required": ["id", "name"]}
            }
        });
        let value = json!({"choice": "yes", "details": {"active": false}});
        assert_eq!(
            messages(&validate(&schema, &value, Mode::Full)),
            [
                "`details.active`: must be true",
                "`details.id`: is required",
                "`details.name`: is required"
            ]
        );
    }

    #[test]
    fn any_of_preserves_optional_tags_and_layer_deletions() {
        let schema = json!({"anyOf": [
            {"properties": {"tag": {"const": 1}}},
            {"properties": {"tag": {"const": 2}}}
        ]});
        assert!(validate(&schema, &json!({}), Mode::Full).is_empty());
        let deletion = json!({"tag": null});
        assert!(validate(&schema, &deletion, Mode::Layer).is_empty());
        assert!(!validate(&schema, &deletion, Mode::Full).is_empty());
    }

    #[test]
    fn nullable_object_reports_all_errors_even_when_its_tag_conflicts() {
        let schema = json!({"anyOf": [
            {"type": "null"},
            {"type": "object", "properties": {"kind": {"const": "a"}}, "required": ["id"]}
        ]});
        let errors = validate(&schema, &json!({"kind": "b"}), Mode::Full);
        assert_eq!(
            messages(&errors),
            [r#"`kind`: must be "a""#, "`id`: is required"]
        );
    }

    #[test]
    fn patterns_are_cached_but_results_are_per_value() {
        let mut patterns = PatternCache::default();
        let schema = json!({"properties": {
            "id": {"pattern": "^x-"},
            "alias": {"pattern": "^x-"},
            "unused": {"pattern": "["},
        }});
        for value in [
            json!({"id": "x-one", "alias": "other"}),
            json!({"id": "bad"}),
            json!({"alias": "x-two"}),
        ] {
            assert_eq!(
                patterns.validate(&schema, &value, Mode::Full),
                validate(&schema, &value, Mode::Full)
            );
        }
        let compiled = patterns.compiled.get_mut().unwrap();
        assert_eq!(compiled.len(), 1);
        assert!(compiled["^x-"].is_some());

        let invalid = json!({"unused": "x"});
        for _ in 0..2 {
            let errors = patterns.validate(&schema, &invalid, Mode::Full);
            assert_eq!(errors[0].pointer, "/unused");
            assert_eq!(
                errors[0].message,
                "schema pattern `[` is not a valid regular expression"
            );
        }
        assert!(patterns.compiled.get_mut().unwrap()["["].is_none());
    }

    #[test]
    fn a_complete_value_passes() {
        let value = json!({
            "max_items": 50,
            "currencies": ["USD", "EUR"],
            "promo": {"code": "FALL26", "discount": 10},
            "timeout": "1m30s",
        });
        assert_eq!(validate(&checkout(), &value, Mode::Full), vec![]);
    }

    #[test]
    fn every_failure_is_reported_where_it_is() {
        let value = json!({
            "max_items": 0,
            "currencies": ["USD", 3],
            "promo": {"code": "FALL26"},
            "timeout": "soon",
            "max_item": 1,
        });
        let mut got = messages(&validate(&checkout(), &value, Mode::Full));
        got.sort();
        assert_eq!(
            got,
            vec![
                "`currencies[1]`: expected a string, found 3",
                "`max_item`: is not a field here; did you mean `max_items`?",
                "`max_items`: must be at least 1",
                "`promo.discount`: is required",
                "`timeout`: must be a duration such as \"30s\", \"250ms\", or \"1h30m\"",
            ]
        );
    }

    #[test]
    fn a_duration_must_fit_every_sdk() {
        let errors =
            |timeout: &str| validate(&checkout(), &json!({ "timeout": timeout }), Mode::Layer);
        // Go's time.Duration is the smallest: int64 nanoseconds.
        let fits = [
            "2562047h47m16.854775807s",
            "9223372036854775807ns",
            "2562047.7880152155h",
            "2562047h47m16.8547758079999s",
            "0.0000000000000000000000000000001s",
        ];
        for timeout in fits {
            assert_eq!(errors(timeout), vec![], "{timeout}");
        }
        let too_long = [
            "2562047h47m16.854775808s",
            "9223372036854775808ns",
            "2562047.7880152156h",
            "2562047h2562047h",
            "99999999999999999999h",
            "999999999999999999999999999999999999999999999999.5h",
        ];
        for timeout in too_long {
            assert_eq!(
                messages(&errors(timeout)),
                vec![
                    "`timeout`: must be at most 2562047h47m16.854775807s (about 292 years), the \
                     maximum duration supported across Encore SDKs"
                ],
                "{timeout}"
            );
        }
    }

    #[test]
    fn integers_must_be_written_as_integers() {
        let errors = validate(&checkout(), &json!({"max_items": 2.0}), Mode::Full);
        assert_eq!(
            messages(&errors),
            vec!["`max_items`: expected an integer, found 2.0"]
        );
    }

    #[test]
    fn a_layer_may_be_partial_and_null_deletes() {
        let schema = checkout();
        assert_eq!(
            validate(&schema, &json!({"promo": {"code": "X"}}), Mode::Layer),
            vec![]
        );
        assert_eq!(
            validate(&schema, &json!({"promo": null}), Mode::Layer),
            vec![]
        );
        // Types are still checked, and unknown fields still caught.
        let errors = validate(
            &schema,
            &json!({"max_items": "ten", "promos": {}}),
            Mode::Layer,
        );
        assert_eq!(errors.len(), 2);
        // An array is replaced whole, so its items are checked in full.
        let schema = Document {
            root: Schema::Object(vec![Property::new(
                "rules",
                Schema::array(Schema::Object(vec![Property::new(
                    "id",
                    Schema::string(),
                    true,
                )])),
                false,
            )]),
            defs: Default::default(),
            description: None,
        }
        .to_json();
        let errors = validate(&schema, &json!({"rules": [{}]}), Mode::Layer);
        assert_eq!(messages(&errors), vec!["`rules[0].id`: is required"]);
    }

    #[test]
    fn a_secret_field_cannot_be_set() {
        let errors = validate(
            &checkout(),
            &json!({"max_items": 1, "api_key": "sk_live"}),
            Mode::Full,
        );
        assert_eq!(errors.len(), 1);
        assert!(errors[0].message.contains("encore secret set StripeKey"));
        assert!(!errors[0].message.contains("sk_live"));
    }

    #[test]
    fn a_tagged_enum_is_checked_against_the_variant_its_tag_names() {
        let schema = Document {
            root: Schema::OneOf(vec![
                Schema::Object(vec![
                    Property::new("kind", Schema::Const(json!("card")), true),
                    Property::new("last4", Schema::string(), true),
                ]),
                Schema::Object(vec![
                    Property::new("kind", Schema::Const(json!("invoice")), true),
                    Property::new("days", Schema::integer(), true),
                ]),
            ]),
            defs: Default::default(),
            description: None,
        }
        .to_json();
        assert_eq!(
            validate(
                &schema,
                &json!({"kind": "card", "last4": "4242"}),
                Mode::Full
            ),
            vec![]
        );
        assert_eq!(
            messages(&validate(&schema, &json!({"kind": "invoice"}), Mode::Full)),
            vec!["`days`: is required"]
        );
        assert_eq!(
            messages(&validate(&schema, &json!({"kind": "cash"}), Mode::Full)),
            vec!["`kind`: must be one of \"card\", \"invoice\""]
        );
    }

    #[test]
    fn an_externally_tagged_enum_explains_itself() {
        let schema = Document {
            root: Schema::OneOf(vec![
                Schema::Enum(vec![json!("Off"), json!("Everyone")]),
                Schema::Object(vec![Property::new(
                    "Percent",
                    Schema::Integer {
                        min: Some(0),
                        max: Some(100),
                    },
                    true,
                )]),
            ]),
            defs: Default::default(),
            description: None,
        }
        .to_json();
        assert_eq!(validate(&schema, &json!("Off"), Mode::Full), vec![]);
        assert_eq!(
            validate(&schema, &json!({"Percent": 10}), Mode::Full),
            vec![]
        );
        assert_eq!(
            messages(&validate(&schema, &json!({"Percent": 101}), Mode::Full)),
            vec!["`Percent`: must be at most 100"]
        );
        assert_eq!(
            messages(&validate(&schema, &json!("Some"), Mode::Full)),
            vec!["must be one of \"Off\", \"Everyone\", \"Percent\""]
        );
    }

    #[test]
    fn recursive_definitions_validate() {
        let schema = Document {
            root: Schema::Ref("Node".into()),
            defs: [(
                "Node".to_string(),
                Schema::Object(vec![
                    Property::new("name", Schema::string(), true),
                    Property::new("children", Schema::array(Schema::Ref("Node".into())), false),
                ]),
            )]
            .into(),
            description: None,
        }
        .to_json();
        let value = json!({"name": "a", "children": [{"name": "b", "children": [{"name": 1}]}]});
        assert_eq!(
            messages(&validate(&schema, &value, Mode::Full)),
            vec!["`children[0].children[0].name`: expected a string, found 1"]
        );
    }
}
