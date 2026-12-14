//! The OpenAPI spec model: the subset of an OpenAPI 3.x document that client
//! generation needs, parsed from the canonical JSON text the parser stores.
//!
//! The document is normalized so backends only deal in named types:
//! - inline object and enum schemas are hoisted into named schemas,
//!   with names derived from their position (`ListUsersResponse`,
//!   `UserAddress`);
//! - `allOf` compositions are merged into plain objects (falling back to
//!   `Any` when a member isn't an object);
//! - 3.0 `nullable: true` and 3.1 `type: ["T", "null"]` / null union members
//!   both become the `nullable` flag.
//!
//! After [`Model::parse`], `InlineObject`, `InlineEnum`, and `AllOf` never
//! appear in a use-site [`Schema`]; objects and enums live in
//! [`Model::schemas`] and are referenced by [`SchemaKind::Ref`]. Cookie
//! parameters are skipped (nothing sensible to generate for
//! service-to-service calls); objects that declare both `properties` and
//! `additionalProperties` keep only the declared properties.

use std::collections::HashMap;

use indexmap::IndexMap;
use serde_json::Value;

use crate::Error;
use crate::emit::pascal;

/// The parsed spec: the operations to generate methods for and the named
/// schemas to generate types for.
pub(crate) struct Model {
    pub operations: Vec<Operation>,
    pub schemas: IndexMap<String, NamedSchema>,
}

/// A named type: a declared `#/components/schemas` entry or a hoisted inline
/// schema.
pub(crate) struct NamedSchema {
    pub doc: Option<String>,
    pub kind: NamedKind,
}

pub(crate) enum NamedKind {
    Object(ObjectSchema),
    /// A closed set of scalar values.
    Enum(EnumValues),
    /// A named schema that is neither an object nor an enum
    /// (arrays, primitives, unions); backends emit a type alias.
    Alias(Schema),
}

#[derive(Clone)]
pub(crate) enum EnumValues {
    Strings(Vec<String>),
    Integers {
        values: Vec<i128>,
        base: Box<Schema>,
    },
}

impl EnumValues {
    /// JSON string and integer literals are also valid Python and TypeScript literals.
    pub fn literals(&self) -> Vec<String> {
        match self {
            Self::Strings(values) => values
                .iter()
                .map(|s| serde_json::to_string(s).unwrap())
                .collect(),
            Self::Integers { values, .. } => values.iter().map(ToString::to_string).collect(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ObjectSchema {
    pub fields: Vec<Field>,
}

#[derive(Clone)]
pub(crate) struct Field {
    /// The wire name, verbatim.
    pub name: String,
    pub doc: Option<String>,
    pub required: bool,
    pub schema: Schema,
}

/// A schema at a use site (field, parameter, body, response).
#[derive(Clone)]
pub(crate) struct Schema {
    pub kind: SchemaKind,
    pub nullable: bool,
}

impl Schema {
    fn new(kind: SchemaKind) -> Self {
        Schema {
            kind,
            nullable: false,
        }
    }

    pub(crate) fn any() -> Self {
        Schema::new(SchemaKind::Any)
    }
}

#[derive(Clone)]
pub(crate) enum SchemaKind {
    /// A reference to a named schema in [`Model::schemas`].
    Ref(String),
    Array(Box<Schema>),
    /// A string-keyed map (`additionalProperties` with no `properties`).
    Map(Box<Schema>),
    /// A `oneOf`/`anyOf` union. Members are refs or primitives, never
    /// inline objects (those get hoisted).
    OneOf(Vec<Schema>),
    Bool,
    Int32,
    Int64,
    Uint64,
    Float,
    Str,
    /// `string` + `format: date-time` (RFC 3339 text on the wire).
    DateTime,
    /// `string` + `format: byte` (base64 text on the wire).
    Bytes,
    /// Anything the model can't type: free-form objects,
    /// unmergeable `allOf`s.
    Any,
    // Transient forms, eliminated by normalization; backends never see them.
    InlineObject(ObjectSchema),
    InlineEnum(EnumValues),
    AllOf(Vec<Schema>),
}

pub(crate) struct Operation {
    /// The `operationId` (a valid identifier; the parser enforces this).
    pub name: String,
    /// The HTTP method, uppercase.
    pub method: String,
    pub path: Vec<PathSeg>,
    pub doc: Option<String>,
    /// Path, query, and header parameters, in declaration order (path-item
    /// level first).
    pub params: Vec<Param>,
    pub request_body: Option<Body>,
    pub response: Response,
    /// The messages it streams, for a stream of Encore's API framework: what
    /// it is connected with is the operation's parameters, and its response,
    /// when the service sends no messages, the stream's last message.
    pub stream: Option<Stream>,
}

/// The messages of a stream, each a JSON value. At least one way has them.
#[derive(Clone)]
pub(crate) enum Stream {
    /// `api.streamIn`: the client sends them.
    In(Schema),
    /// `api.streamOut`: the client is sent them.
    Out(Schema),
    /// `api.streamInOut`.
    InOut { incoming: Schema, outgoing: Schema },
}

impl Stream {
    fn schemas(&self) -> Vec<&Schema> {
        match self {
            Stream::In(s) | Stream::Out(s) => vec![s],
            Stream::InOut { incoming, outgoing } => vec![incoming, outgoing],
        }
    }
}

impl Operation {
    /// The path parameters in path order.
    pub(crate) fn path_params(&self) -> Vec<&Param> {
        self.path
            .iter()
            .filter_map(|seg| match seg {
                PathSeg::Param(name) | PathSeg::Wildcard(name) => self
                    .params
                    .iter()
                    .find(|p| p.location == ParamLocation::Path && &p.name == name),
                PathSeg::Literal(_) => None,
            })
            .collect()
    }

    pub(crate) fn query_and_header_params(&self) -> Vec<&Param> {
        self.params
            .iter()
            .filter(|p| p.location != ParamLocation::Path)
            .collect()
    }
}

pub(crate) enum PathSeg {
    Literal(String),
    /// A `{name}` template parameter (whole segment).
    Param(String),
    /// A `{*name}` wildcard, the last segment of a path of Encore's API
    /// framework: the rest of the path, slashes and all.
    Wildcard(String),
}

pub(crate) struct Param {
    /// The wire name, verbatim.
    pub name: String,
    pub location: ParamLocation,
    pub required: bool,
    pub doc: Option<String>,
    pub schema: Schema,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParamLocation {
    Path,
    Query,
    Header,
}

pub(crate) enum Body {
    /// An `application/json` body with the given schema.
    Json(Schema),
    /// Any other content type; the client sends raw bytes.
    Raw { content_type: String },
}

pub(crate) enum Response {
    /// No content (204, or a 2xx without a body).
    Unit,
    /// An `application/json` body with the given schema.
    Json(Schema),
    /// A non-JSON body; the client returns raw bytes.
    Raw,
    /// A `text/event-stream` body: server-sent events whose `data` payloads
    /// have the given schema. Only transports with a streaming story (the
    /// gateway client) surface this as a typed stream; the plain-HTTP
    /// backends treat it like [`Response::Raw`].
    Sse(Schema),
}

impl Model {
    pub fn parse(json: &str) -> Result<Self, Error> {
        Self::parse_inner(json, false)
    }

    /// Parses the document the parser makes of a service's framework
    /// endpoints, whose streams are the operations' `x-encore-stream`.
    pub fn parse_framework(json: &str) -> Result<Self, Error> {
        Self::parse_inner(json, true)
    }

    /// [`parse_exposed`](Self::parse_exposed), of framework endpoints.
    pub fn parse_framework_exposed(json: &str) -> Result<Self, Error> {
        let mut model = Self::parse_inner(json, true)?;
        model.prune_unreachable();
        Ok(model)
    }

    /// Leaves out the streams, and the types only they refer to.
    pub fn drop_streams(&mut self) {
        self.operations.retain(|op| op.stream.is_none());
        self.prune_unreachable();
    }

    /// Whether any operation is a stream.
    pub fn has_streams(&self) -> bool {
        self.operations.iter().any(|op| op.stream.is_some())
    }

    /// Parses a document narrowed to the operations a gateway exposes (by
    /// the parser, from the app's expose rules), then prunes named schemas
    /// the operations never reach, so a public client leaks no internal type
    /// shapes.
    pub fn parse_exposed(json: &str) -> Result<Self, Error> {
        let mut model = Self::parse_inner(json, false)?;
        model.prune_unreachable();
        Ok(model)
    }

    fn parse_inner(json: &str, framework: bool) -> Result<Self, Error> {
        let doc: Value =
            serde_json::from_str(json).map_err(|e| Error::InvalidOpenApi(format!("{e}")))?;
        let mut norm = Normalizer::new(&doc);
        norm.framework = framework;

        // Named schemas first, so operation-level hoists never steal a
        // declared name. Sorted: serde_json map order is a build-graph
        // feature (`preserve_order`), and generated output must not be.
        let mut declared: Vec<String> = doc
            .pointer("/components/schemas")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        declared.sort();
        for name in &declared {
            norm.normalize_named(name)?;
        }

        let mut operations = Vec::new();
        if let Some(paths) = doc.get("paths").and_then(Value::as_object) {
            let mut sorted_paths: Vec<(&String, &Value)> = paths.iter().collect();
            sorted_paths.sort_by_key(|(template, _)| template.as_str());
            for (template, item) in sorted_paths {
                if !template.starts_with('/') {
                    continue; // Extension keys (x-*).
                }
                let Some(item) = item.as_object() else {
                    continue;
                };
                let shared_params = item.get("parameters");
                for method in METHODS {
                    let Some(op) = item.get(*method) else {
                        continue;
                    };
                    operations.push(norm.parse_operation(template, method, op, shared_params)?);
                }
            }
        }
        operations.sort_by(|a, b| a.name.cmp(&b.name));

        Ok(Model {
            operations,
            schemas: norm.schemas,
        })
    }

    /// Drops named schemas not reachable from any operation. Only meaningful
    /// after exposure filtering — an unfiltered parse references every
    /// declared schema deliberately (declared types are part of the API).
    fn prune_unreachable(&mut self) {
        fn walk(
            schema: &Schema,
            schemas: &IndexMap<String, NamedSchema>,
            live: &mut std::collections::HashSet<String>,
        ) {
            match &schema.kind {
                SchemaKind::Ref(name) => {
                    if live.insert(name.clone())
                        && let Some(named) = schemas.get(name)
                    {
                        match &named.kind {
                            NamedKind::Object(o) => {
                                for f in &o.fields {
                                    walk(&f.schema, schemas, live);
                                }
                            }
                            NamedKind::Alias(inner) => walk(inner, schemas, live),
                            NamedKind::Enum(_) => {}
                        }
                    }
                }
                SchemaKind::Array(inner) | SchemaKind::Map(inner) => walk(inner, schemas, live),
                SchemaKind::OneOf(members) | SchemaKind::AllOf(members) => {
                    for m in members {
                        walk(m, schemas, live);
                    }
                }
                SchemaKind::InlineObject(o) => {
                    for f in &o.fields {
                        walk(&f.schema, schemas, live);
                    }
                }
                _ => {}
            }
        }

        let mut live = std::collections::HashSet::new();
        for op in &self.operations {
            for p in &op.params {
                walk(&p.schema, &self.schemas, &mut live);
            }
            if let Some(Body::Json(s)) = &op.request_body {
                walk(s, &self.schemas, &mut live);
            }
            if let Response::Json(s) | Response::Sse(s) = &op.response {
                walk(s, &self.schemas, &mut live);
            }
            for s in op.stream.iter().flat_map(Stream::schemas) {
                walk(s, &self.schemas, &mut live);
            }
        }
        self.schemas.retain(|name, _| live.contains(name));
    }
}

const METHODS: &[&str] = &[
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];

/// Parses and normalizes schemas, owning the named-schema table and the
/// hoisting of inline schemas into it.
struct Normalizer<'a> {
    doc: &'a Value,
    /// Whether the document is of framework endpoints.
    framework: bool,
    schemas: IndexMap<String, NamedSchema>,
    /// Normalization state per declared name, for allOf cycle detection.
    states: HashMap<String, State>,
    /// Every declared schema name, reserved up front so hoisted names never
    /// collide with a schema that just hasn't been parsed yet.
    reserved: std::collections::HashSet<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    InProgress,
    Done,
}

impl<'a> Normalizer<'a> {
    fn new(doc: &'a Value) -> Self {
        let reserved = doc
            .pointer("/components/schemas")
            .and_then(Value::as_object)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        Normalizer {
            doc,
            framework: false,
            schemas: IndexMap::new(),
            states: HashMap::new(),
            reserved,
        }
    }

    /// Ensures the declared schema `name` is parsed, normalized, and present
    /// in `self.schemas`.
    fn normalize_named(&mut self, name: &str) -> Result<(), Error> {
        if self.states.contains_key(name) {
            // Done, or a cycle (the caller handles InProgress).
            return Ok(());
        }
        let Some(raw) = self
            .doc
            .pointer(&format!("/components/schemas/{}", escape_pointer(name)))
        else {
            return Err(Error::InvalidOpenApi(format!(
                "$ref to undeclared schema {name:?}"
            )));
        };
        self.states.insert(name.to_string(), State::InProgress);
        let doc_text = doc_of(raw);
        let parsed = self.parse_value(raw, &mut Vec::new())?;
        let kind = match self.normalize(parsed, name)? {
            Normalized::Object(o) => NamedKind::Object(o),
            Normalized::Enum(vals) => NamedKind::Enum(vals),
            Normalized::Schema(s) => NamedKind::Alias(s),
        };
        self.states.insert(name.to_string(), State::Done);
        self.schemas.insert(
            name.to_string(),
            NamedSchema {
                doc: doc_text,
                kind,
            },
        );
        Ok(())
    }

    /// Normalizes a use-site schema: merges allOf, hoists inline
    /// objects/enums under `hint`, and recurses into containers. The result
    /// contains no transient kinds.
    fn normalize_use(&mut self, s: Schema, hint: &str) -> Result<Schema, Error> {
        let nullable = s.nullable;
        let kind = match self.normalize(s, hint)? {
            Normalized::Object(o) => SchemaKind::Ref(self.hoist(hint, NamedKind::Object(o))),
            Normalized::Enum(vals) => SchemaKind::Ref(self.hoist(hint, NamedKind::Enum(vals))),
            Normalized::Schema(s2) => {
                return Ok(Schema {
                    kind: s2.kind,
                    nullable: nullable || s2.nullable,
                });
            }
        };
        Ok(Schema { kind, nullable })
    }

    /// The shared normalization core: returns an object/enum (for the caller
    /// to name) or a plain schema.
    fn normalize(&mut self, s: Schema, hint: &str) -> Result<Normalized, Error> {
        let nullable = s.nullable;
        Ok(match s.kind {
            SchemaKind::InlineObject(o) => Normalized::Object(self.normalize_fields(o, hint)?),
            SchemaKind::InlineEnum(vals) => Normalized::Enum(vals),
            SchemaKind::AllOf(members) => match self.merge_all_of(members, hint)? {
                Some(o) => Normalized::Object(o),
                None => Normalized::Schema(Schema {
                    kind: SchemaKind::Any,
                    nullable,
                }),
            },
            SchemaKind::Array(inner) => {
                let inner = self.normalize_use(*inner, &format!("{hint}Item"))?;
                Normalized::Schema(Schema {
                    kind: SchemaKind::Array(Box::new(inner)),
                    nullable,
                })
            }
            SchemaKind::Map(inner) => {
                let inner = self.normalize_use(*inner, &format!("{hint}Value"))?;
                Normalized::Schema(Schema {
                    kind: SchemaKind::Map(Box::new(inner)),
                    nullable,
                })
            }
            SchemaKind::OneOf(members) => {
                let mut out = Vec::new();
                let mut nullable = nullable;
                for (i, m) in members.into_iter().enumerate() {
                    // A `{"type": "null"}` member is 3.1 nullability.
                    if is_pure_null_marker(&m) {
                        nullable = true;
                        continue;
                    }
                    out.push(self.normalize_use(m, &format!("{hint}Option{}", i + 1))?);
                }
                match out.len() {
                    0 => Normalized::Schema(Schema {
                        kind: SchemaKind::Any,
                        nullable,
                    }),
                    1 => {
                        let only = out.into_iter().next().unwrap();
                        Normalized::Schema(Schema {
                            kind: only.kind,
                            nullable: nullable || only.nullable,
                        })
                    }
                    _ => Normalized::Schema(Schema {
                        kind: SchemaKind::OneOf(out),
                        nullable,
                    }),
                }
            }
            SchemaKind::Ref(name) => {
                self.normalize_named(&name)?;
                Normalized::Schema(Schema {
                    kind: SchemaKind::Ref(name),
                    nullable,
                })
            }
            kind => Normalized::Schema(Schema { kind, nullable }),
        })
    }

    fn normalize_fields(&mut self, mut o: ObjectSchema, hint: &str) -> Result<ObjectSchema, Error> {
        for field in &mut o.fields {
            let hint = format!("{hint}{}", pascal(&field.name));
            let s = std::mem::replace(&mut field.schema, Schema::any());
            field.schema = self.normalize_use(s, &hint)?;
        }
        Ok(o)
    }

    /// Merges allOf members into one object. Returns None (→ Any) when a
    /// member isn't an object or the composition is cyclic.
    fn merge_all_of(
        &mut self,
        members: Vec<Schema>,
        hint: &str,
    ) -> Result<Option<ObjectSchema>, Error> {
        let mut fields: IndexMap<String, Field> = IndexMap::new();
        for m in members {
            let obj = match m.kind {
                SchemaKind::InlineObject(o) => self.normalize_fields(o, hint)?,
                SchemaKind::Ref(name) => {
                    if self.states.get(name.as_str()) == Some(&State::InProgress) {
                        return Ok(None); // allOf cycle.
                    }
                    self.normalize_named(&name)?;
                    match &self.schemas[&name].kind {
                        NamedKind::Object(o) => o.clone(),
                        _ => return Ok(None),
                    }
                }
                SchemaKind::AllOf(inner) => match self.merge_all_of(inner, hint)? {
                    Some(o) => o,
                    None => return Ok(None),
                },
                _ => return Ok(None),
            };
            for f in obj.fields {
                // Later members win, but a field required anywhere stays
                // required (all constraints apply in allOf).
                let required = f.required
                    || fields
                        .get(&f.name)
                        .map(|prev| prev.required)
                        .unwrap_or(false);
                fields.insert(f.name.clone(), Field { required, ..f });
            }
        }
        Ok(Some(ObjectSchema {
            fields: fields.into_values().collect(),
        }))
    }

    /// Adds a hoisted schema under `hint` (deduplicated) and returns the
    /// final name.
    fn hoist(&mut self, hint: &str, kind: NamedKind) -> String {
        let base = pascal(hint);
        let mut name = base.clone();
        let mut n = 2;
        while self.reserved.contains(&name) || self.schemas.contains_key(&name) {
            name = format!("{base}{n}");
            n += 1;
        }
        self.reserved.insert(name.clone());
        self.states.insert(name.clone(), State::Done);
        self.schemas
            .insert(name.clone(), NamedSchema { doc: None, kind });
        name
    }

    // --- Raw parsing (JSON → transient IR) --------------------------------

    /// Parses a schema value into the transient IR. `stack` tracks non-schema
    /// `$ref` pointers to reject cycles through unnamed locations.
    fn parse_value(&self, v: &Value, stack: &mut Vec<String>) -> Result<Schema, Error> {
        let Some(obj) = v.as_object() else {
            // `true` is a valid (free-form) schema in 3.1.
            return Ok(Schema::any());
        };

        if let Some(target) = obj.get("$ref").and_then(Value::as_str) {
            if let Some(name) = target.strip_prefix("#/components/schemas/")
                && !name.contains('/')
            {
                return Ok(Schema::new(SchemaKind::Ref(unescape_pointer(name))));
            }
            // A ref to some other location: inline it.
            if stack.iter().any(|s| s == target) {
                return Err(Error::InvalidOpenApi(format!(
                    "cyclic $ref through {target:?}"
                )));
            }
            let Some(resolved) = resolve_ref(self.doc, target) else {
                return Err(Error::InvalidOpenApi(format!(
                    "unresolvable $ref {target:?}"
                )));
            };
            stack.push(target.to_string());
            let out = self.parse_value(resolved, stack)?;
            stack.pop();
            return Ok(out);
        }

        let mut nullable = obj
            .get("nullable")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        // The `type` keyword: a string, or (3.1) an array of strings.
        let mut ty: Option<&str> = obj.get("type").and_then(Value::as_str);
        let mut extra_types = 0;
        if let Some(types) = obj.get("type").and_then(Value::as_array) {
            for t in types {
                match t.as_str() {
                    Some("null") => nullable = true,
                    Some(t) => {
                        if ty.is_some() {
                            extra_types += 1;
                        } else {
                            ty = Some(t);
                        }
                    }
                    None => {}
                }
            }
        }
        if extra_types > 0 {
            // A genuine multi-type schema; nothing sensible to generate.
            return Ok(Schema {
                kind: SchemaKind::Any,
                nullable,
            });
        }

        if let Some(members) = obj.get("allOf").and_then(Value::as_array) {
            let members = members
                .iter()
                .map(|m| self.parse_value(m, stack))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(Schema {
                kind: SchemaKind::AllOf(members),
                nullable,
            });
        }
        if let Some(members) = one_of_members(obj) {
            let members = members
                .iter()
                .map(|m| self.parse_value(m, stack))
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(Schema {
                kind: SchemaKind::OneOf(members),
                nullable,
            });
        }

        // Recognize homogeneous string enums, including those with no explicit type.
        if let (Some("string") | None, Some(values)) =
            (ty, obj.get("enum").and_then(Value::as_array))
            && let Some(values) = values
                .iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()
        {
            return Ok(Schema {
                kind: SchemaKind::InlineEnum(EnumValues::Strings(values)),
                nullable,
            });
        }

        let format = obj.get("format").and_then(Value::as_str);
        let has_props = obj.get("properties").and_then(Value::as_object).is_some();
        let kind = match ty {
            Some("object") | None if has_props => {
                SchemaKind::InlineObject(self.parse_object(obj, stack)?)
            }
            Some("object") | None
                if obj.get("additionalProperties").is_some()
                    && !matches!(obj.get("additionalProperties"), Some(Value::Bool(false))) =>
            {
                let inner = match obj.get("additionalProperties") {
                    Some(Value::Bool(true)) | None => Schema::any(),
                    Some(v) => self.parse_value(v, stack)?,
                };
                SchemaKind::Map(Box::new(inner))
            }
            Some("object") => SchemaKind::Any,
            Some("array") | None if obj.get("items").is_some() => {
                let inner = match obj.get("items") {
                    Some(v) => self.parse_value(v, stack)?,
                    None => Schema::any(),
                };
                SchemaKind::Array(Box::new(inner))
            }
            Some("array") => SchemaKind::Array(Box::new(Schema::any())),
            Some("string") => match format {
                Some("date-time") => SchemaKind::DateTime,
                Some("byte") => SchemaKind::Bytes,
                _ => SchemaKind::Str,
            },
            Some("integer") => match format {
                Some("int64") => SchemaKind::Int64,
                Some("uint64") => SchemaKind::Uint64,
                _ => SchemaKind::Int32,
            },
            Some("number") => SchemaKind::Float,
            Some("boolean") => SchemaKind::Bool,
            Some("null") => {
                nullable = true;
                SchemaKind::Any
            }
            _ => SchemaKind::Any,
        };
        if matches!(
            kind,
            SchemaKind::Int32 | SchemaKind::Int64 | SchemaKind::Uint64
        ) && let Some(values) = obj.get("enum").and_then(Value::as_array)
            && !values.is_empty()
            && let Some(values) = values
                .iter()
                .map(|v| {
                    v.as_i64()
                        .map(i128::from)
                        .or_else(|| v.as_u64().map(i128::from))
                })
                .collect::<Option<Vec<_>>>()
        {
            // An unformatted integer can exceed int32. Choose a base that can
            // represent every member before emitting typed constants.
            let base = match kind {
                SchemaKind::Int32 if values.iter().all(|v| i32::try_from(*v).is_ok()) => {
                    SchemaKind::Int32
                }
                SchemaKind::Uint64 if values.iter().all(|v| u64::try_from(*v).is_ok()) => {
                    SchemaKind::Uint64
                }
                _ if values.iter().all(|v| i64::try_from(*v).is_ok()) => SchemaKind::Int64,
                _ if values.iter().all(|v| u64::try_from(*v).is_ok()) => SchemaKind::Uint64,
                _ => return Ok(Schema { kind, nullable }),
            };
            return Ok(Schema {
                kind: SchemaKind::InlineEnum(EnumValues::Integers {
                    values,
                    base: Box::new(Schema::new(base)),
                }),
                nullable,
            });
        }
        Ok(Schema { kind, nullable })
    }

    fn parse_object(
        &self,
        obj: &serde_json::Map<String, Value>,
        stack: &mut Vec<String>,
    ) -> Result<ObjectSchema, Error> {
        let required: Vec<&str> = obj
            .get("required")
            .and_then(Value::as_array)
            .map(|r| r.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let mut fields = Vec::new();
        if let Some(props) = obj.get("properties").and_then(Value::as_object) {
            // Sorted: field order must not depend on serde_json's
            // `preserve_order` feature (see `Model::parse`).
            let mut sorted: Vec<(&String, &Value)> = props.iter().collect();
            sorted.sort_by_key(|(name, _)| name.as_str());
            for (name, prop) in sorted {
                fields.push(Field {
                    name: name.clone(),
                    doc: doc_of(prop),
                    required: required.contains(&name.as_str()),
                    schema: self.parse_value(prop, stack)?,
                });
            }
        }
        Ok(ObjectSchema { fields })
    }

    // --- Operations --------------------------------------------------------

    fn parse_operation(
        &mut self,
        template: &str,
        method: &str,
        op: &Value,
        shared_params: Option<&Value>,
    ) -> Result<Operation, Error> {
        let loc = format!("{} {}", method.to_uppercase(), template);
        let name = op
            .get("operationId")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::InvalidOpenApi(format!("{loc}: missing operationId")))?
            .to_string();
        let hint = pascal(&name);

        let path = parse_path(template);

        // Path-item parameters first, operation parameters overriding on
        // (name, location).
        let mut params: Vec<Param> = Vec::new();
        for src in [shared_params, op.get("parameters")].into_iter().flatten() {
            for p in src.as_array().into_iter().flatten() {
                let p = self.resolve_component(p)?;
                let Some(param) = self.parse_param(&p, &hint)? else {
                    continue; // Cookie parameter.
                };
                if let Some(prev) = params
                    .iter_mut()
                    .find(|q| q.name == param.name && q.location == param.location)
                {
                    *prev = param;
                } else {
                    params.push(param);
                }
            }
        }
        // Path params are always required.
        for p in &mut params {
            if p.location == ParamLocation::Path {
                p.required = true;
            }
        }

        let request_body = match op.get("requestBody") {
            Some(rb) => {
                let rb = self.resolve_component(rb)?;
                self.parse_body(&rb, &hint)?
            }
            None => None,
        };

        let response = match op.get("responses") {
            Some(resps) => self.parse_response(resps, &hint)?,
            None => Response::Unit,
        };

        let stream = match op.get("x-encore-stream") {
            Some(messages) if self.framework => self.parse_stream(messages, &hint)?,
            _ => None,
        };

        Ok(Operation {
            name,
            method: method.to_uppercase(),
            path,
            doc: doc_of(op),
            params,
            request_body,
            response,
            stream,
        })
    }

    fn parse_stream(&mut self, messages: &Value, hint: &str) -> Result<Option<Stream>, Error> {
        let mut message = |way: &str, hint: String| -> Result<Option<Schema>, Error> {
            let Some(v) = messages.get(way) else {
                return Ok(None);
            };
            let raw = self.parse_value(v, &mut Vec::new())?;
            self.normalize_use(raw, &hint).map(Some)
        };
        let incoming = message("incoming", format!("{hint}Request"))?;
        // A stream's response is its answer's name.
        let outgoing = message("outgoing", format!("{hint}Response"))?;
        Ok(match (incoming, outgoing) {
            (Some(incoming), Some(outgoing)) => Some(Stream::InOut { incoming, outgoing }),
            (Some(s), None) => Some(Stream::In(s)),
            (None, Some(s)) => Some(Stream::Out(s)),
            (None, None) => None,
        })
    }

    fn parse_param(&mut self, p: &Value, hint: &str) -> Result<Option<Param>, Error> {
        let name = p
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::InvalidOpenApi("parameter without a name".into()))?
            .to_string();
        let location = match p.get("in").and_then(Value::as_str) {
            Some("path") => ParamLocation::Path,
            Some("query") => ParamLocation::Query,
            Some("header") => ParamLocation::Header,
            Some("cookie") => return Ok(None),
            other => {
                return Err(Error::InvalidOpenApi(format!(
                    "parameter {name:?}: invalid location {other:?}"
                )));
            }
        };
        let schema = match p.get("schema") {
            Some(s) => {
                let raw = self.parse_value(s, &mut Vec::new())?;
                self.normalize_use(raw, &format!("{hint}{}", pascal(&name)))?
            }
            None => Schema::any(),
        };
        Ok(Some(Param {
            required: p.get("required").and_then(Value::as_bool).unwrap_or(false),
            doc: doc_of(p),
            name,
            location,
            schema,
        }))
    }

    fn parse_body(&mut self, rb: &Value, hint: &str) -> Result<Option<Body>, Error> {
        let Some(content) = rb.get("content").and_then(Value::as_object) else {
            return Ok(None);
        };
        if let Some(media) = json_media(content) {
            let schema = match media.get("schema") {
                Some(s) => {
                    let raw = self.parse_value(s, &mut Vec::new())?;
                    self.normalize_use(raw, &format!("{hint}Request"))?
                }
                None => Schema::any(),
            };
            return Ok(Some(Body::Json(schema)));
        }
        // Deterministic pick among non-JSON content types.
        let mut keys: Vec<&String> = content.keys().collect();
        keys.sort();
        match keys.first() {
            Some(ct) => Ok(Some(Body::Raw {
                content_type: (*ct).clone(),
            })),
            None => Ok(None),
        }
    }

    fn parse_response(&mut self, resps: &Value, hint: &str) -> Result<Response, Error> {
        let Some(resps) = resps.as_object() else {
            return Ok(Response::Unit);
        };
        // The lowest 2xx status, then `default`.
        let mut codes: Vec<&String> = resps
            .keys()
            .filter(|k| k.starts_with('2') && k.len() == 3)
            .collect();
        codes.sort();
        let chosen = codes
            .first()
            .copied()
            .or_else(|| resps.keys().find(|k| *k == "default"));
        let Some(code) = chosen else {
            return Ok(Response::Unit);
        };
        let resp = self.resolve_component(&resps[code])?;
        let Some(content) = resp.get("content").and_then(Value::as_object) else {
            return Ok(Response::Unit);
        };
        // Server-sent events, before the JSON pick: an event stream is the
        // more specific declaration of intent.
        if let Some(media) = content.get("text/event-stream") {
            let schema = match media.get("schema") {
                Some(s) => {
                    let raw = self.parse_value(s, &mut Vec::new())?;
                    self.normalize_use(raw, &format!("{hint}Event"))?
                }
                None => Schema::any(),
            };
            return Ok(Response::Sse(schema));
        }
        if let Some(media) = json_media(content) {
            let schema = match media.get("schema") {
                Some(s) => {
                    let raw = self.parse_value(s, &mut Vec::new())?;
                    self.normalize_use(raw, &format!("{hint}Response"))?
                }
                None => Schema::any(),
            };
            return Ok(Response::Json(schema));
        }
        if content.is_empty() {
            return Ok(Response::Unit);
        }
        Ok(Response::Raw)
    }

    /// Resolves a `$ref` to a non-schema component (parameter, requestBody,
    /// response); passes other values through.
    fn resolve_component(&self, v: &Value) -> Result<Value, Error> {
        match v.get("$ref").and_then(Value::as_str) {
            Some(target) => match resolve_ref(self.doc, target) {
                Some(resolved) => Ok(resolved.clone()),
                None => Err(Error::InvalidOpenApi(format!(
                    "unresolvable $ref {target:?}"
                ))),
            },
            None => Ok(v.clone()),
        }
    }
}

enum Normalized {
    Object(ObjectSchema),
    Enum(EnumValues),
    Schema(Schema),
}

/// Whether a normalized `Any` came from a bare `{"type": "null"}` marker.
/// (Any+nullable can only arise that way among oneOf members: free-form
/// members parse as Any without the nullable flag.)
fn is_pure_null_marker(s: &Schema) -> bool {
    matches!(s.kind, SchemaKind::Any) && s.nullable
}

/// The JSON media object of a `content` map, preferring the first JSON-ish
/// content type in sorted key order (serde_json map order is a build-graph
/// feature; see `Model::parse`).
fn json_media(content: &serde_json::Map<String, Value>) -> Option<&Value> {
    let mut keys: Vec<&String> = content.keys().filter(|k| is_json_content_type(k)).collect();
    keys.sort();
    keys.first().map(|k| &content[k.as_str()])
}

fn is_json_content_type(ct: &str) -> bool {
    let base = ct.split(';').next().unwrap_or(ct).trim();
    base == "application/json" || base.ends_with("+json")
}

fn parse_path(template: &str) -> Vec<PathSeg> {
    template
        .split('/')
        .skip(1)
        .filter(|s| !s.is_empty())
        .map(
            |seg| match seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                Some(name) => match name.strip_prefix('*') {
                    Some(name) => PathSeg::Wildcard(name.to_string()),
                    None => PathSeg::Param(name.to_string()),
                },
                None => PathSeg::Literal(seg.to_string()),
            },
        )
        .collect()
}

fn doc_of(v: &Value) -> Option<String> {
    v.get("summary")
        .and_then(Value::as_str)
        .or_else(|| v.get("description").and_then(Value::as_str))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn one_of_members(obj: &serde_json::Map<String, Value>) -> Option<&Vec<Value>> {
    obj.get("oneOf")
        .or_else(|| obj.get("anyOf"))
        .and_then(Value::as_array)
}

/// Resolves an internal `#/...` JSON pointer.
fn resolve_ref<'a>(doc: &'a Value, target: &str) -> Option<&'a Value> {
    let pointer = target.strip_prefix('#')?;
    doc.pointer(pointer)
}

fn escape_pointer(s: &str) -> String {
    s.replace('~', "~0").replace('/', "~1")
}

fn unescape_pointer(s: &str) -> String {
    s.replace("~1", "/").replace("~0", "~")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: serde_json::Value) -> Model {
        Model::parse(&json.to_string()).expect("parse")
    }

    #[test]
    fn resolves_refs_and_nullability() {
        let m = parse(serde_json::json!({
            "openapi": "3.0.3",
            "components": {"schemas": {
                "User": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {
                        "id": {"type": "integer", "format": "int64"},
                        "email": {"type": "string", "nullable": true},
                        "bio": {"type": ["string", "null"]},
                        "friend": {"$ref": "#/components/schemas/User"}
                    }
                }
            }}
        }));
        let NamedKind::Object(o) = &m.schemas["User"].kind else {
            panic!("expected object")
        };
        assert_eq!(o.fields.len(), 4);
        // Field order depends on serde_json's map ordering; look up by name.
        let field = |name: &str| o.fields.iter().find(|f| f.name == name).expect(name);
        assert!(matches!(field("id").schema.kind, SchemaKind::Int64));
        assert!(field("id").required);
        assert!(field("email").schema.nullable, "3.0 nullable");
        assert!(field("bio").schema.nullable, "3.1 null type");
        assert!(matches!(&field("friend").schema.kind, SchemaKind::Ref(n) if n == "User"));
    }

    #[test]
    fn merges_all_of_and_hoists_inline_objects() {
        let m = parse(serde_json::json!({
            "openapi": "3.1.0",
            "components": {"schemas": {
                "Base": {
                    "type": "object",
                    "required": ["id"],
                    "properties": {"id": {"type": "string"}}
                },
                "Extended": {
                    "allOf": [
                        {"$ref": "#/components/schemas/Base"},
                        {"type": "object", "properties": {
                            "nested": {"type": "object", "properties": {"x": {"type": "integer"}}}
                        }}
                    ]
                }
            }}
        }));
        let NamedKind::Object(o) = &m.schemas["Extended"].kind else {
            panic!("expected merged object")
        };
        assert_eq!(o.fields.len(), 2);
        assert!(o.fields[0].required);
        // The inline nested object was hoisted under a position-derived name.
        assert!(matches!(&o.fields[1].schema.kind, SchemaKind::Ref(n) if n == "ExtendedNested"));
        assert!(m.schemas.contains_key("ExtendedNested"));
    }

    #[test]
    fn all_of_cycle_falls_back_to_any() {
        let m = parse(serde_json::json!({
            "openapi": "3.0.0",
            "components": {"schemas": {
                "A": {"allOf": [{"$ref": "#/components/schemas/B"}]},
                "B": {"allOf": [{"$ref": "#/components/schemas/A"}]}
            }}
        }));
        assert!(matches!(
            &m.schemas["A"].kind,
            NamedKind::Alias(s) if matches!(s.kind, SchemaKind::Any)
        ));
    }

    #[test]
    fn operations_pick_responses_and_hoist_bodies() {
        let m = parse(serde_json::json!({
            "openapi": "3.0.3",
            "paths": {
                "/users/{id}": {
                    "parameters": [
                        {"name": "id", "in": "path", "schema": {"type": "integer", "format": "int64"}}
                    ],
                    "patch": {
                        "operationId": "updateUser",
                        "requestBody": {"content": {"application/json": {"schema": {
                            "type": "object", "properties": {"name": {"type": "string"}}
                        }}}},
                        "responses": {
                            "204": {"description": "no content"},
                            "200": {"description": "ok", "content": {"application/json": {"schema": {
                                "type": "object", "properties": {"ok": {"type": "boolean"}}
                            }}}}
                        }
                    }
                }
            }
        }));
        assert_eq!(m.operations.len(), 1);
        let op = &m.operations[0];
        assert_eq!(op.name, "updateUser");
        assert_eq!(op.method, "PATCH");
        let [p] = op.path_params()[..] else { panic!() };
        assert!(p.required, "path params forced required");
        assert!(
            matches!(&op.request_body, Some(Body::Json(s)) if matches!(&s.kind, SchemaKind::Ref(n) if n == "UpdateUserRequest"))
        );
        // 200 wins over 204 (lowest 2xx).
        assert!(
            matches!(&op.response, Response::Json(s) if matches!(&s.kind, SchemaKind::Ref(n) if n == "UpdateUserResponse"))
        );
    }

    #[test]
    fn maps_enums_and_raw_content() {
        let m = parse(serde_json::json!({
            "openapi": "3.0.3",
            "paths": {
                "/avatar": {
                    "get": {
                        "operationId": "getAvatar",
                        "responses": {"200": {"description": "img", "content": {"image/png": {}}}}
                    }
                }
            },
            "components": {"schemas": {
                "Meta": {"type": "object", "additionalProperties": {"type": "string"}},
                "Status": {"type": "string", "enum": ["on", "off"]}
            }}
        }));
        assert!(
            matches!(&m.schemas["Meta"].kind, NamedKind::Alias(s) if matches!(s.kind, SchemaKind::Map(_)))
        );
        assert!(
            matches!(&m.schemas["Status"].kind, NamedKind::Enum(EnumValues::Strings(v)) if v.len() == 2)
        );
        assert!(matches!(m.operations[0].response, Response::Raw));
    }
}
