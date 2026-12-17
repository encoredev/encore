//! Decoding a request into the argument of the endpoint's handler, as one of
//! its request encodings describes it: each parameter from where it travels,
//! coerced to its schema's type, the JSON body's fields beside them, and the
//! whole checked against the request's schema.
//!
//! This module knows nothing of JavaScript: it produces a JSON value and the
//! places in it that are `Date`s, which the napi layer turns into a JS value.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;

use encore_appconfig::validate::{Mode, PatternCache};
use serde::Deserialize;
use serde_json::{Map, Number, Value};

/// One request encoding, as the generated entry describes it (the
/// `RequestEncoding` of `@encore.dev/framework/internal`).
#[derive(Debug, Clone, Deserialize)]
pub struct Encoding {
    /// The methods the encoding is for, uppercase.
    #[serde(default)]
    pub methods: Vec<String>,
    /// The fields travelling outside the body.
    #[serde(default)]
    pub params: Vec<Param>,
    /// The JSON Schema of the whole request object; absent for an endpoint
    /// without a request.
    #[serde(default)]
    pub schema: Option<Value>,
}

/// A request field travelling outside the body.
#[derive(Debug, Clone, Deserialize)]
pub struct Param {
    /// The property in the request object.
    pub field: String,
    /// The name on the wire.
    pub name: String,
    pub location: Location,
    /// The field's JSON Schema, its `$ref`s resolved.
    pub schema: Value,
    #[serde(default)]
    pub optional: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Location {
    Path,
    Query,
    Header,
    Cookie,
}

impl Location {
    /// What a field in this location is called, in messages.
    fn noun(self) -> &'static str {
        match self {
            Location::Path => "path parameter",
            Location::Query => "query parameter",
            Location::Header => "header",
            Location::Cookie => "cookie",
        }
    }
}

/// What a request is, to its decoder. Header names may have any case.
#[derive(Debug)]
pub struct Request<'a> {
    pub method: &'a str,
    /// The route's parameters, percent-decoded.
    pub path_params: &'a HashMap<String, String>,
    /// The raw query string, without the `?`.
    pub query: &'a str,
    /// The headers as name-value pairs, a repeated header repeated.
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
}

/// The handler's argument: a JSON object, and the places in it holding
/// `Date`s.
#[derive(Debug, Clone, PartialEq)]
pub struct Decoded {
    pub value: Value,
    pub dates: Dates,
}

/// Where a decoded value holds `Date`s, as milliseconds since the Unix epoch:
/// a tree mirroring the value's, array elements keyed by their index.
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Dates {
    #[default]
    None,
    /// The value here is a date.
    Here(f64),
    /// Members of the object or array here hold dates.
    Within(BTreeMap<String, Dates>),
}

impl Dates {
    pub fn child(&self, key: &str) -> Option<&Dates> {
        match self {
            Dates::Within(children) => children.get(key),
            _ => None,
        }
    }

    fn insert(&mut self, path: &[String], millis: f64) {
        let Some((first, rest)) = path.split_first() else {
            *self = Dates::Here(millis);
            return;
        };
        if !matches!(self, Dates::Within(_)) {
            *self = Dates::Within(BTreeMap::new());
        }
        if let Dates::Within(children) = self {
            children
                .entry(first.clone())
                .or_default()
                .insert(rest, millis);
        }
    }
}

/// Why a request cannot be decoded: what the client got wrong, each reason
/// naming the field it is about. Answered as `invalid_argument`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError {
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    /// The field, as the client knows it: `the query parameter "limit"`,
    /// `` the field `user.name` ``, or `the request body`.
    pub at: String,
    pub message: String,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, issue) in self.issues.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{}: {}", issue.at, issue.message)?;
        }
        Ok(())
    }
}

impl DecodeError {
    fn one(at: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            issues: vec![Issue {
                at: at.into(),
                message: message.into(),
            }],
        }
    }
}

/// Why an encoding cannot be decoded with: a mistake in the descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodingError(pub String);

impl fmt::Display for EncodingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A request encoding, ready to decode requests with.
#[derive(Debug)]
pub struct Decoder {
    params: Vec<CompiledParam>,
    query: HashMap<String, QueryField>,
    cookies: HashMap<String, usize>,
    schema: Option<Value>,
    patterns: PatternCache,
}

#[derive(Debug)]
struct CompiledParam {
    param: Param,
    kind: Kind,
    array: bool,
    /// Index in the query or cookie values, shared by fields reading the same name.
    slot: usize,
}

#[derive(Debug)]
struct QueryField {
    slot: usize,
    array: bool,
}

/// What a parameter's values are coerced to.
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    String,
    Number,
    Integer,
    Boolean,
    /// One of several: the first of them a value coerces to, strings last.
    Union(Vec<Kind>),
}

impl Decoder {
    pub fn new(encoding: Encoding) -> Result<Self, EncodingError> {
        let mut params = Vec::with_capacity(encoding.params.len());
        let mut query = HashMap::new();
        let mut cookies = HashMap::new();
        for param in encoding.params {
            let (kind, array) = param_kind(&param.schema).ok_or_else(|| {
                EncodingError(format!(
                    "the {} {:?} (field {:?}) must be a string, number, boolean, enum, date, \
                     or an array of one; got schema {}",
                    param.location.noun(),
                    param.name,
                    param.field,
                    param.schema
                ))
            })?;
            if array && matches!(param.location, Location::Path | Location::Cookie) {
                return Err(EncodingError(format!(
                    "the {} {:?} cannot be an array; only header and query parameters can be arrays",
                    param.location.noun(),
                    param.name
                )));
            }
            let slot = match param.location {
                Location::Query => {
                    let slot = query.len();
                    let field = query
                        .entry(param.name.clone())
                        .or_insert(QueryField { slot, array });
                    field.array |= array;
                    field.slot
                }
                Location::Cookie => {
                    let slot = cookies.len();
                    *cookies.entry(param.name.clone()).or_insert(slot)
                }
                _ => 0,
            };
            params.push(CompiledParam {
                param,
                kind,
                array,
                slot,
            });
        }
        if let Some(schema) = &encoding.schema {
            if !schema.is_object() {
                return Err(EncodingError(format!(
                    "request schema must be a JSON Schema object, got: {schema}"
                )));
            }
        }
        Ok(Self {
            params,
            query,
            cookies,
            schema: encoding.schema,
            patterns: PatternCache::default(),
        })
    }

    /// Decodes `req` into the handler's argument.
    pub fn decode(&self, req: &Request<'_>) -> Result<Decoded, DecodeError> {
        let mut obj = if body_method(req.method) {
            parse_body(req.body)?
        } else {
            Map::new()
        };

        let query = self.parse_query(req.query);
        let cookies = self.parse_cookies(req.headers);
        let mut issues = Vec::new();
        for p in &self.params {
            // Whatever the body holds for a field that travels elsewhere, the
            // field's location decides.
            obj.remove(&p.param.field);
            let raw: &[&str] = match p.param.location {
                Location::Path => &req
                    .path_params
                    .get(&p.param.name)
                    .map(|v| vec![v.as_str()])
                    .unwrap_or_default(),
                Location::Query => {
                    let Some(values) = query.get(p.slot) else {
                        continue;
                    };
                    values
                }
                Location::Header => &req
                    .headers
                    .iter()
                    .filter(|(k, _)| k.eq_ignore_ascii_case(&p.param.name))
                    .map(|(_, v)| v.as_str())
                    .collect::<Vec<_>>(),
                Location::Cookie => match cookies.get(p.slot) {
                    Some(Some(value)) => &[value.as_ref()],
                    _ => continue,
                },
            };
            match p.coerce(raw) {
                Ok(Some(v)) => {
                    obj.insert(p.param.field.clone(), v);
                }
                Ok(None) => {}
                Err(message) => issues.push(Issue {
                    at: p.describe(),
                    message,
                }),
            }
        }
        if !issues.is_empty() {
            return Err(DecodeError { issues });
        }

        let value = Value::Object(obj);
        match &self.schema {
            Some(schema) => conform(schema, &self.patterns, value, |path| {
                self.describe_path(path)
            }),
            None => Ok(Decoded {
                value,
                dates: Dates::None,
            }),
        }
    }

    /// Scan once, retaining only the values the handler reads. A scalar
    /// uses the first occurrence, even if it is empty or fails coercion.
    fn parse_query<'a>(&self, query: &'a str) -> Vec<Vec<&'a str>> {
        if query.is_empty() || self.query.is_empty() {
            return Vec::new();
        }
        let mut values = vec![Vec::new(); self.query.len()];
        // Arrays keep the scan open for later occurrences.
        let mut remaining = self.query.len();
        for pair in query.split('&').filter(|s| !s.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let Some(field) = self.query.get(unescape_query(name).as_ref()) else {
                continue;
            };
            let slot = &mut values[field.slot];
            if field.array {
                slot.push(value);
            } else if slot.is_empty() {
                slot.push(value);
                remaining -= 1;
                if remaining == 0 {
                    break;
                }
            }
        }
        values
    }

    /// Cookies are scalar. Keep the first occurrence across all headers,
    /// including empty values, and stop once every requested name is present.
    fn parse_cookies<'a>(&self, headers: &'a [(String, String)]) -> Vec<Option<Cow<'a, str>>> {
        if self.cookies.is_empty() {
            return Vec::new();
        }
        let mut remaining = self.cookies.len();
        let mut values = Vec::new();
        for (key, header) in headers {
            if !key.eq_ignore_ascii_case("cookie") {
                continue;
            }
            if values.is_empty() {
                values.resize(remaining, None);
            }
            for part in header.split(';') {
                let Some((name, value)) = part.trim().split_once('=') else {
                    continue;
                };
                if let Some(&slot) = self.cookies.get(name.trim())
                    && values[slot].is_none()
                {
                    values[slot] = Some(unescape_cookie(value));
                    remaining -= 1;
                    if remaining == 0 {
                        return values;
                    }
                }
            }
        }
        values
    }

    fn describe_path(&self, path: &[String]) -> String {
        if let [field] = path {
            if let Some(p) = self.params.iter().find(|p| &p.param.field == field) {
                return p.describe();
            }
        }
        describe_field(path, "the request")
    }
}

/// The messages of a stream's client, ready to decode: each of them a JSON
/// value of a schema.
#[derive(Debug)]
pub struct MessageDecoder {
    schema: Value,
    patterns: PatternCache,
}

impl MessageDecoder {
    pub fn new(schema: Value) -> Result<Self, EncodingError> {
        if !schema.is_object() {
            return Err(EncodingError(format!(
                "message schema must be a JSON Schema object, got: {schema}"
            )));
        }
        Ok(Self {
            schema,
            patterns: PatternCache::default(),
        })
    }

    /// Decodes a message into what the handler receives.
    pub fn decode(&self, data: &[u8]) -> Result<Decoded, DecodeError> {
        let value = serde_json::from_slice(data)
            .map_err(|e| DecodeError::one("the message", format!("is not valid JSON: {e}")))?;
        conform(&self.schema, &self.patterns, value, |path| {
            describe_field(path, "the message")
        })
    }
}

/// `value` as `schema` has it: checked against it, the members it does not
/// declare dropped, its `Date`s found. `describe` names the field at a path,
/// for what is wrong with it.
fn conform(
    schema: &Value,
    patterns: &PatternCache,
    mut value: Value,
    describe: impl Fn(&[String]) -> String,
) -> Result<Decoded, DecodeError> {
    let errors = patterns.validate(schema, &value, Mode::Full);
    if !errors.is_empty() {
        return Err(DecodeError {
            issues: sorted(
                errors
                    .into_iter()
                    .map(|e| Issue {
                        at: describe(&pointer_path(&e.pointer)),
                        message: wire_wording(&e.message),
                    })
                    .collect(),
            ),
        });
    }
    let mut dates = Dates::None;
    let mut walk = Walk {
        root: schema,
        patterns,
        dates: &mut dates,
        issues: Vec::new(),
        path: Vec::new(),
        depth: 0,
        strip: true,
    };
    walk.walk(schema, &mut value);
    if !walk.issues.is_empty() {
        let issues = walk
            .issues
            .into_iter()
            .map(|(path, message)| Issue {
                at: describe(&path),
                message,
            })
            .collect();
        return Err(DecodeError {
            issues: sorted(issues),
        });
    }
    Ok(Decoded { value, dates })
}

/// The path a JSON pointer names.
fn pointer_path(pointer: &str) -> Vec<String> {
    pointer
        .split('/')
        .skip(1)
        .map(|t| t.replace("~1", "/").replace("~0", "~"))
        .collect()
}

/// The field at `path`, for a message; `whole` when it is the value itself.
fn describe_field(path: &[String], whole: &str) -> String {
    if path.is_empty() {
        return whole.to_string();
    }
    let mut out = String::new();
    for token in path {
        if !token.is_empty() && token.bytes().all(|b| b.is_ascii_digit()) {
            out.push_str(&format!("[{token}]"));
        } else {
            if !out.is_empty() {
                out.push('.');
            }
            out.push_str(token);
        }
    }
    format!("the field `{out}`")
}

impl CompiledParam {
    fn describe(&self) -> String {
        format!("the {} {:?}", self.param.location.noun(), self.param.name)
    }

    /// The field's value from its raw values: `None` when it has none. An
    /// empty value is no value, except for a string.
    fn coerce(&self, raw: &[&str]) -> Result<Option<Value>, String> {
        let coerce = |s: &str| match self.param.location {
            Location::Query => coerce_one(&self.kind, &unescape_query(s)),
            _ => coerce_one(&self.kind, s),
        };
        if self.array {
            let mut items = Vec::with_capacity(raw.len());
            for r in raw {
                if let Some(v) = coerce(r)? {
                    items.push(v);
                }
            }
            if items.is_empty() {
                return Ok(None);
            }
            return Ok(Some(Value::Array(items)));
        }
        match raw.first() {
            Some(r) => coerce(r),
            None => Ok(None),
        }
    }
}

/// Sorts `issues` by field and message so errors are reported deterministically
/// regardless of whether serde_json's `preserve_order` feature is enabled.
fn sorted(mut issues: Vec<Issue>) -> Vec<Issue> {
    issues.sort_by(|a, b| (&a.at, &a.message).cmp(&(&b.at, &b.message)));
    issues
}

fn body_method(method: &str) -> bool {
    !matches!(method, "GET" | "HEAD" | "DELETE")
}

fn parse_body(body: &[u8]) -> Result<Map<String, Value>, DecodeError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(obj)) => Ok(obj),
        Ok(other) => Err(DecodeError::one(
            "the request body",
            format!(
                "must be a JSON object, not {}",
                match other {
                    Value::Null => "null",
                    Value::Bool(_) => "a boolean",
                    Value::Number(_) => "a number",
                    Value::String(_) => "a string",
                    Value::Array(_) => "an array",
                    Value::Object(_) => unreachable!(),
                }
            ),
        )),
        Err(e) => Err(DecodeError::one(
            "the request body",
            format!("is not valid JSON: {e}"),
        )),
    }
}

/// Adapts config-file validation wording for API request messages.
fn wire_wording(message: &str) -> String {
    message.replace("a table of fields", "an object")
}

fn coerce_one(kind: &Kind, raw: &str) -> Result<Option<Value>, String> {
    if raw.is_empty() && *kind != Kind::String {
        if let Kind::Union(kinds) = kind {
            if kinds.contains(&Kind::String) {
                return Ok(Some(Value::String(String::new())));
            }
        }
        return Ok(None);
    }
    match kind {
        Kind::String => Ok(Some(Value::String(raw.to_string()))),
        Kind::Integer => parse_integer(raw)
            .map(Some)
            .ok_or_else(|| format!("{raw:?} is not an integer")),
        Kind::Number => parse_number(raw)
            .map(Some)
            .ok_or_else(|| format!("{raw:?} is not a number")),
        Kind::Boolean => parse_bool(raw)
            .map(|b| Some(Value::Bool(b)))
            .ok_or_else(|| format!("{raw:?} is not a boolean (true or false)")),
        Kind::Union(kinds) => {
            for k in kinds {
                let v = match k {
                    Kind::Integer => parse_integer(raw),
                    Kind::Number => parse_number(raw),
                    Kind::Boolean => parse_bool(raw).map(Value::Bool),
                    Kind::String => Some(Value::String(raw.to_string())),
                    Kind::Union(_) => None,
                };
                if v.is_some() {
                    return Ok(v);
                }
            }
            Err(format!("{raw:?} does not match any allowed type"))
        }
    }
}

fn parse_integer(raw: &str) -> Option<Value> {
    if let Ok(i) = raw.parse::<i64>() {
        return Some(Value::Number(i.into()));
    }
    raw.parse::<u64>().ok().map(|u| Value::Number(u.into()))
}

fn parse_number(raw: &str) -> Option<Value> {
    if let Some(v) = parse_integer(raw) {
        return Some(v);
    }
    // Rust accepts "inf" and "NaN", which are not valid JSON numbers.
    let f = raw.parse::<f64>().ok().filter(|f| f.is_finite())?;
    Number::from_f64(f).map(Value::Number)
}

/// Parses a boolean using Go's `strconv.ParseBool` rules, matching the Go framework.
fn parse_bool(raw: &str) -> Option<bool> {
    match raw {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Some(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Some(false),
        _ => None,
    }
}

/// Resolves the target coercion kind for a parameter's schema and whether it
/// is an array. Returns `None` for unsupported parameter schemas.
/// Follows `$ref`s within the schema's `$defs` so named scalar aliases resolve
/// to their underlying scalar kind.
fn param_kind(schema: &Value) -> Option<(Kind, bool)> {
    let root = schema;
    let schema = deref(root, schema)?;
    if schema.get("type").and_then(Value::as_str) == Some("array") {
        let items = schema.get("items")?;
        return scalar_kind(root, items).map(|k| (k, true));
    }
    scalar_kind(root, schema).map(|k| (k, false))
}

fn scalar_kind(root: &Value, schema: &Value) -> Option<Kind> {
    let obj = match deref(root, schema)? {
        Value::Bool(true) => return Some(Kind::String),
        Value::Object(obj) => obj,
        _ => return None,
    };
    if let Some(Value::Array(branches)) = obj.get("anyOf").or_else(|| obj.get("oneOf")) {
        let mut kinds = Vec::new();
        for b in branches {
            if b.get("type").and_then(Value::as_str) == Some("null") {
                continue;
            }
            match scalar_kind(root, b)? {
                Kind::Union(ks) => kinds.extend(ks),
                k => kinds.push(k),
            }
        }
        return union(kinds);
    }
    match obj.get("type") {
        Some(Value::String(t)) => type_kind(t),
        Some(Value::Array(ts)) => union(
            ts.iter()
                .filter_map(Value::as_str)
                .filter(|t| *t != "null")
                .map(type_kind)
                .collect::<Option<Vec<_>>>()?,
        ),
        Some(_) => None,
        None => {
            let values: Vec<&Value> = match (obj.get("enum"), obj.get("const")) {
                (Some(Value::Array(vs)), _) => vs.iter().collect(),
                (_, Some(c)) => vec![c],
                // Unconstrained schema: keep the raw string value.
                _ => return Some(Kind::String),
            };
            union(
                values
                    .into_iter()
                    .map(|v| match v {
                        Value::String(_) => Some(Kind::String),
                        Value::Number(n) if n.is_f64() => Some(Kind::Number),
                        Value::Number(_) => Some(Kind::Integer),
                        Value::Bool(_) => Some(Kind::Boolean),
                        _ => None,
                    })
                    .collect::<Option<Vec<_>>>()?,
            )
        }
    }
}

fn type_kind(t: &str) -> Option<Kind> {
    match t {
        "string" => Some(Kind::String),
        "number" => Some(Kind::Number),
        "integer" => Some(Kind::Integer),
        "boolean" => Some(Kind::Boolean),
        _ => None,
    }
}

/// Combines `kinds` into a single `Kind`, trying strings last.
fn union(mut kinds: Vec<Kind>) -> Option<Kind> {
    kinds.dedup();
    let mut unique: Vec<Kind> = Vec::new();
    for k in kinds {
        if !unique.contains(&k) {
            unique.push(k);
        }
    }
    match unique.len() {
        0 => None,
        1 => unique.pop(),
        _ => {
            unique.sort_by_key(|k| match k {
                Kind::Integer => 0,
                Kind::Number => 1,
                Kind::Boolean => 2,
                Kind::String => 3,
                Kind::Union(_) => 4,
            });
            Some(Kind::Union(unique))
        }
    }
}

/// Decode form escapes without allocating for plain names and values.
fn unescape_query(s: &str) -> Cow<'_, str> {
    if s.contains('+') {
        return Cow::Owned(
            percent_encoding::percent_decode_str(&s.replace('+', " "))
                .decode_utf8_lossy()
                .into_owned(),
        );
    }
    percent_encoding::percent_decode_str(s).decode_utf8_lossy()
}

/// Strip surrounding quotes and decode escapes in a requested cookie.
/// Keep invalid UTF-8 escapes verbatim. Unlike query values, `+` is literal.
fn unescape_cookie(value: &str) -> Cow<'_, str> {
    let value = value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value);
    percent_encoding::percent_decode_str(value)
        .decode_utf8()
        .unwrap_or(Cow::Borrowed(value))
}

/// Maximum `$ref` / nesting depth before rejecting a schema or value as cyclic.
const MAX_DEPTH: u32 = 128;

/// Walks a validated value against its schema to locate `Date` fields and
/// verify string formats not enforced by the validator.
struct Walk<'a> {
    root: &'a Value,
    patterns: &'a PatternCache,
    dates: &'a mut Dates,
    issues: Vec<(Vec<String>, String)>,
    path: Vec<String>,
    depth: u32,
    /// Whether undeclared object properties are stripped (disabled inside
    /// ambiguous union branches; see [`Walk::walk`]).
    strip: bool,
}

/// Follows `$ref` pointers in `schema` relative to `root`, returning `None` on
/// a dangling or cyclic reference.
fn deref<'a>(root: &'a Value, mut schema: &'a Value) -> Option<&'a Value> {
    let mut hops = 0;
    while let Some(reference) = schema.get("$ref").and_then(Value::as_str) {
        let path = reference.strip_prefix('#')?;
        let mut node = root;
        for token in path.split('/').skip(1) {
            let token = token.replace("~1", "/").replace("~0", "~");
            node = node.get(token.as_str())?;
        }
        schema = node;
        hops += 1;
        if hops > MAX_DEPTH {
            return None;
        }
    }
    Some(schema)
}

impl<'a> Walk<'a> {
    fn resolve(&self, schema: &'a Value) -> Option<&'a Value> {
        deref(self.root, schema)
    }

    /// Walks `value` and strips object properties not declared by `schema`
    /// (unless `additionalProperties` is present), matching Go's `encoding/json`
    /// behavior so unknown fields never reach the handler. Stripping is skipped
    /// when a value matches multiple union branches.
    fn walk(&mut self, schema: &'a Value, value: &mut Value) {
        if self.depth > MAX_DEPTH {
            // Cannot safely verify nested dates and formats beyond the depth limit.
            self.issue("is nested too deeply".to_string());
            return;
        }
        let Some(schema) = self.resolve(schema) else {
            return;
        };
        let Value::Object(s) = schema else { return };

        for key in ["anyOf", "oneOf"] {
            if let Some(Value::Array(branches)) = s.get(key) {
                let mut matching = branches.iter().filter(|b| self.shallow_match(b, value));
                if let Some(branch) = matching.next() {
                    let strip = self.strip;
                    self.strip = strip && matching.next().is_none();
                    self.depth += 1;
                    self.walk(branch, value);
                    self.depth -= 1;
                    self.strip = strip;
                }
            }
        }

        // Alternative rules (`IsEmail | IsURL`): of each group, one
        // alternative holds, formats and all.
        if let Some(Value::Array(groups)) = s.get(ANY_OF_RULES) {
            for group in groups {
                let Value::Array(alternatives) = group else {
                    continue;
                };
                if !alternatives
                    .iter()
                    .any(|alt| rules_hold(self.patterns, alt, value))
                {
                    let wanted: Vec<String> = alternatives.iter().map(describe_rules).collect();
                    self.issue(format!(
                        "{} is none of what it may be: {}",
                        shown(value),
                        wanted.join(", or ")
                    ));
                }
            }
        }

        match value {
            Value::String(text) => self.string(s, text),
            Value::Array(items) => {
                if let Some(item_schema) = s.get("items") {
                    if items.len() > 1 && self.plain_items(item_schema, items.len()) {
                        return;
                    }
                    for (i, item) in items.iter_mut().enumerate() {
                        self.path.push(i.to_string());
                        self.depth += 1;
                        self.walk(item_schema, item);
                        self.depth -= 1;
                        self.path.pop();
                    }
                }
            }
            Value::Object(members) => {
                let props = s.get("properties").and_then(Value::as_object);
                if let Some(props) = props {
                    if self.strip && !s.contains_key("additionalProperties") {
                        members.retain(|key, _| props.contains_key(key));
                    }
                }
                let extra = s.get("additionalProperties").filter(|v| v.is_object());
                for (key, member) in members.iter_mut() {
                    let Some(member_schema) = props.and_then(|p| p.get(key)).or(extra) else {
                        continue;
                    };
                    self.path.push(key.clone());
                    self.depth += 1;
                    self.walk(member_schema, member);
                    self.depth -= 1;
                    self.path.pop();
                }
            }
            _ => {}
        }
    }

    // Validation already checked these keywords. A plain item or a union
    // of plain branches needs no stripping, format checks or date conversion.
    // Check once per array instead of matching each item against the enum again.
    fn plain_items(&self, schema: &'a Value, count: usize) -> bool {
        // An item and its union branch each consume one level in walk.
        if self.depth + 2 > MAX_DEPTH {
            return false;
        }
        let plain = |s: &Map<String, Value>| {
            s.keys()
                .all(|k| matches!(k.as_str(), "type" | "const" | "enum"))
        };
        let Some(Value::Object(s)) = self.resolve(schema) else {
            return false;
        };
        if s.len() == 1
            && let Some(Value::Array(branches)) = s.get("anyOf")
        {
            // Avoid inspecting a large union for just a few items.
            return branches.len() <= count
                && branches.iter().all(
                    |branch| matches!(self.resolve(branch), Some(Value::Object(b)) if plain(b)),
                );
        }
        plain(s)
    }

    fn string(&mut self, s: &Map<String, Value>, text: &str) {
        let is_date = s.get("x-encore-date").and_then(Value::as_bool) == Some(true);
        let format = s.get("format").and_then(Value::as_str);
        if is_date || format == Some("date-time") {
            match chrono::DateTime::parse_from_rfc3339(text) {
                Ok(t) if is_date => {
                    self.dates.insert(&self.path, t.timestamp_millis() as f64);
                }
                Ok(_) => {}
                Err(_) => self.issue(format!(
                    "{text:?} is not a date and time, such as \"2026-01-02T15:04:05Z\" (RFC 3339)"
                )),
            }
            return;
        }
        match format {
            Some("email") if !is_email(text) => {
                self.issue(format!("{text:?} is not an email address"))
            }
            Some("uri") if !is_uri(text) => self.issue(format!("{text:?} is not a URL")),
            _ => {}
        }
    }

    fn issue(&mut self, message: String) {
        self.issues.push((self.path.clone(), message));
    }

    /// Checks whether `value` matches the top-level type, `const`, or `enum`
    /// of `schema` to identify which union branch a valid value took.
    fn shallow_match(&self, schema: &'a Value, value: &Value) -> bool {
        let Some(schema) = self.resolve(schema) else {
            return false;
        };
        let Value::Object(s) = schema else {
            return schema.as_bool().unwrap_or(false);
        };
        if let Some(c) = s.get("const") {
            return c == value;
        }
        if let Some(Value::Array(options)) = s.get("enum") {
            return options.contains(value);
        }
        match s.get("type") {
            Some(Value::String(t)) => type_is(t, value),
            Some(Value::Array(ts)) => ts
                .iter()
                .filter_map(Value::as_str)
                .any(|t| type_is(t, value)),
            _ => true,
        }
    }
}

/// The keyword of a schema's alternative rules, as the entry is generated
/// with them (`encore_tsapi::codegen`): groups, each the alternatives one of
/// which a value satisfies. An alternative is a schema of rules alone, with
/// nothing to refer to.
const ANY_OF_RULES: &str = "x-encore-any-of";

/// Whether `value` satisfies every rule of the alternative `rules`: what the
/// validator checks, and the formats and nested alternatives it does not.
fn rules_hold(patterns: &PatternCache, rules: &Value, value: &Value) -> bool {
    if !patterns.validate(rules, value, Mode::Full).is_empty() {
        return false;
    }
    if let Value::String(text) = value {
        match rules.get("format").and_then(Value::as_str) {
            Some("email") if !is_email(text) => return false,
            Some("uri") if !is_uri(text) => return false,
            _ => {}
        }
    }
    match rules.get(ANY_OF_RULES) {
        Some(Value::Array(groups)) => groups.iter().all(|group| {
            group.as_array().is_none_or(|alternatives| {
                alternatives
                    .iter()
                    .any(|alt| rules_hold(patterns, alt, value))
            })
        }),
        _ => true,
    }
}

/// The rules of an alternative, for a message.
fn describe_rules(rules: &Value) -> String {
    let mut parts = Vec::new();
    let Some(obj) = rules.as_object() else {
        return "anything".to_string();
    };
    for (key, v) in obj {
        parts.push(match (key.as_str(), v) {
            ("format", Value::String(f)) if f == "email" => "an email address".to_string(),
            ("format", Value::String(f)) if f == "uri" => "a URL".to_string(),
            ("minLength", n) => format!("at least {n} characters long"),
            ("maxLength", n) => format!("at most {n} characters long"),
            ("minItems", n) => format!("of at least {n} elements"),
            ("maxItems", n) => format!("of at most {n} elements"),
            ("minimum", n) => format!("at least {n}"),
            ("maximum", n) => format!("at most {n}"),
            ("pattern", Value::String(p)) => format!("matching /{p}/"),
            _ => continue,
        });
    }
    if parts.is_empty() {
        "anything".to_string()
    } else {
        parts.join(" and ")
    }
}

/// A value, for a message: a string or a number as written, anything else
/// by what it is.
fn shown(value: &Value) -> String {
    match value {
        Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null => value.to_string(),
        Value::Array(_) => "the array".to_string(),
        Value::Object(_) => "the object".to_string(),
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

/// Loose email check: non-empty local part, `@`, and a domain containing a dot.
fn is_email(s: &str) -> bool {
    let Some((local, domain)) = s.rsplit_once('@') else {
        return false;
    };
    !local.is_empty()
        && !local.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !s.chars().any(char::is_whitespace)
}

/// Absolute URI check: a valid scheme, a colon, and a non-empty remainder.
fn is_uri(s: &str) -> bool {
    let Some((scheme, rest)) = s.split_once(':') else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        && !rest.is_empty()
        && !s.chars().any(char::is_whitespace)
}

#[cfg(test)]
mod tests;
