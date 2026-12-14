//! The endpoints a service declares with Encore's API framework, as the
//! document its clients are generated from (ADR 0022): OpenAPI 3.x, which the
//! generators read already, with what it has no words for as extensions.
//!
//! - A stream's messages are `x-encore-stream`: `{"incoming": …, "outgoing":
//!   …}`, the schemas of what the client sends and is sent, either left out
//!   when there is none.
//! - A path's wildcard is `{*name}`, its parameter `name`.
//!
//! It holds what a client needs and nothing else, so that a consumer's clients
//! change only when its target's types, paths or docs do: not how a request
//! is routed to a handler, nor what is recorded of it. Left out of it are:
//!
//! - raw endpoints, which have no types to call them with;
//! - cookies: a service caller can send a `Cookie` header, and a browser sends
//!   its own, to another origin only when its fetch asks for credentials;
//! - of a response, what is not in its body: headers and cookies, and the
//!   status code.
//!
//! JSON Schema has no type parameters, so a generic type is a schema per use
//! of it, named after its arguments (`Page<User>` is `PageUser`).
//!
//! [`published`] is another document of them, for `encore gen openapi` (ADR
//! 0023): what people and their tools read, which may change as it likes.

use std::collections::{BTreeMap, BTreeSet};

use encore_apimodel::{
    Endpoint, Literal, Param, RequestEncoding, Schema, SchemaKind, ServiceApi, StringFormat,
    StructField, TypeDecl, TypeRef,
};
use serde_json::{Map, Value, json};

use super::openapi::canonical_json;

mod publish;

pub use publish::published;

/// How many uses of generic types are written out: a type that holds itself
/// with ever other arguments never ends, and is any value past it.
const MAX_SCHEMAS: usize = 2000;

/// How deep and how long the arguments of one use are, as JSON: those of a
/// type that never ends grow with every use, doubling where it names them
/// twice, and are any value past either.
const MAX_ARG_DEPTH: usize = 32;
const MAX_ARG_LEN: usize = 16 << 10;

/// The document of `api`'s endpoints, as canonical JSON text; `None` when no
/// client can call any of them.
pub fn document(api: &ServiceApi) -> Option<String> {
    let mut cx = Schemas::new(&api.types);
    let mut paths: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for ep in api.endpoints.iter().filter(|ep| !ep.raw) {
        let Some((method, op)) = operation(ep, &mut cx) else {
            continue;
        };
        paths
            .entry(ep.path.template())
            .or_default()
            .insert(method.to_ascii_lowercase(), op);
    }
    if paths.is_empty() {
        return None;
    }
    Some(canonical_json(&json!({
        "openapi": "3.1.0",
        "paths": paths,
        "components": { "schemas": cx.finish() },
    })))
}

/// The method a client calls `ep` with, and the operation it is there.
fn operation(ep: &Endpoint, cx: &mut Schemas<'_>) -> Option<(String, Value)> {
    let method = client_method(ep)?;
    let request = ep.request.iter().find(|r| r.methods.contains(&method));
    let mut op = json!({ "operationId": ep.name });
    if let Some(doc) = &ep.doc {
        op["description"] = json!(doc);
    }
    if let Some(req) = request {
        op["parameters"] = parameters(req, cx);
        if let Some(body) = &req.body {
            op["requestBody"] = json!({
                "required": true,
                "content": { "application/json": { "schema": cx.render(body) } },
            });
        }
    }
    let mut answer = json!({ "description": "" });
    if let Some(body) = ep.response.as_ref().and_then(|r| r.body.as_ref()) {
        answer["content"] = json!({ "application/json": { "schema": cx.render(body) } });
    }
    op["responses"] = json!({ "200": answer });
    if let Some(stream) = &ep.stream {
        let mut messages = Map::new();
        for (way, schema) in [
            ("incoming", &stream.incoming),
            ("outgoing", &stream.outgoing),
        ] {
            if let Some(schema) = schema {
                messages.insert(way.into(), cx.render(schema));
            }
        }
        op["x-encore-stream"] = Value::Object(messages);
    }
    Some((method, op))
}

/// The method a client calls `ep` with: of those it answers, the one its
/// request reads naturally with. A request goes in a body where it may, and a
/// call without one is a GET.
fn client_method(ep: &Endpoint) -> Option<String> {
    let order: &[&str] = match ep.request.is_empty() {
        true => &["GET", "POST", "PUT", "PATCH", "DELETE"],
        false => &["POST", "PUT", "PATCH", "GET", "DELETE"],
    };
    order
        .iter()
        .find(|m| ep.methods.iter().any(|have| have == *m))
        .map(|m| m.to_string())
        .or_else(|| ep.methods.first().cloned())
}

fn parameters(req: &RequestEncoding, cx: &mut Schemas<'_>) -> Value {
    let mut out = Vec::new();
    let locations: [(&str, &[Param]); 3] = [
        ("path", &req.path),
        ("query", &req.query),
        ("header", &req.header),
    ];
    for (location, params) in locations {
        for p in params {
            let mut param = json!({
                "name": p.name,
                "in": location,
                "required": location == "path" || !p.optional,
                "schema": cx.render(&p.schema),
            });
            if let Some(doc) = &p.doc {
                param["description"] = json!(doc);
            }
            out.push(param);
        }
    }
    Value::Array(out)
}

/// The document's named schemas: a type's, or a use of a generic one's.
struct Schemas<'a> {
    types: BTreeMap<&'a TypeRef, &'a TypeDecl>,
    /// Each type's name, unique in the service.
    names: BTreeMap<&'a TypeRef, String>,
    taken: BTreeSet<String>,
    /// The schema of each use rendered or to be, by the type and its
    /// arguments, as canonical JSON.
    uses: BTreeMap<(&'a TypeRef, String), String>,
    /// The uses to be rendered, with their arguments.
    todo: Vec<(&'a TypeDecl, Vec<Value>, String)>,
    out: Map<String, Value>,
}

impl<'a> Schemas<'a> {
    fn new(types: &'a [TypeDecl]) -> Self {
        let mut cx = Schemas {
            types: types.iter().map(|t| (&t.ty, t)).collect(),
            names: BTreeMap::new(),
            taken: BTreeSet::new(),
            uses: BTreeMap::new(),
            todo: Vec::new(),
            out: Map::new(),
        };
        for t in types {
            let name = cx.unique(&t.ty.name);
            cx.names.insert(&t.ty, name);
        }
        cx
    }

    fn unique(&mut self, base: &str) -> String {
        let mut name = base.to_string();
        let mut n = 2;
        while !self.taken.insert(name.clone()) {
            name = format!("{base}{n}");
            n += 1;
        }
        name
    }

    /// The schemas of every use rendered, and of those they hold.
    fn finish(mut self) -> Map<String, Value> {
        while let Some((decl, args, name)) = self.todo.pop() {
            let mut schema = self.schema(&decl.schema, &args);
            if !decl.enum_values.is_empty() {
                schema["enum"] = json!(decl.enum_values);
            }
            if let (Some(doc), Value::Object(s)) = (&decl.doc, &mut schema) {
                s.insert("description".into(), json!(doc));
            }
            self.out.insert(name, schema);
        }
        self.out
    }

    /// `schema`, of no generic type's declaration.
    fn render(&mut self, schema: &Schema) -> Value {
        self.schema(schema, &[])
    }

    /// `schema`, `args` standing for the enclosing type's parameters.
    fn schema(&mut self, schema: &Schema, args: &[Value]) -> Value {
        let out = match &schema.kind {
            SchemaKind::String(StringFormat::Plain) => json!({ "type": "string" }),
            SchemaKind::String(StringFormat::DateTime) => {
                json!({ "type": "string", "format": "date-time" })
            }
            SchemaKind::String(StringFormat::Uuid) => {
                json!({ "type": "string", "format": "uuid" })
            }
            SchemaKind::Bool => json!({ "type": "boolean" }),
            // A number inside a string is a string to whoever sends it.
            SchemaKind::Int {
                stringified: true, ..
            }
            | SchemaKind::Float {
                stringified: true, ..
            } => json!({ "type": "string" }),
            SchemaKind::Int { bits, unsigned, .. } => {
                // An unsigned number of 32 bits needs 64 with a sign.
                let format = match (bits, unsigned) {
                    (64, true) => "uint64",
                    (64, false) | (32, true) => "int64",
                    _ => "int32",
                };
                json!({ "type": "integer", "format": format })
            }
            SchemaKind::Float { .. } => json!({ "type": "number" }),
            SchemaKind::Bytes { .. } => json!({ "type": "string", "format": "byte" }),
            SchemaKind::Any => json!({}),
            SchemaKind::Struct { fields, additional } => match additional {
                Some(value) if fields.is_empty() => json!({
                    "type": "object",
                    "additionalProperties": self.schema(value, args),
                }),
                _ => self.object(fields, args),
            },
            SchemaKind::Array { items, .. } => json!({
                "type": "array",
                "items": self.schema(items, args),
            }),
            SchemaKind::Map { value, .. } => json!({
                "type": "object",
                "additionalProperties": self.schema(value, args),
            }),
            SchemaKind::Ref { ty, args: given } => {
                let given = given.iter().map(|a| self.schema(a, args)).collect();
                self.reference(ty, given)
            }
            SchemaKind::TypeParam(i) => args.get(*i as usize).cloned().unwrap_or(json!({})),
            SchemaKind::Literal(Literal::Str(s)) => json!({ "type": "string", "enum": [s] }),
            SchemaKind::Literal(Literal::Number(_)) => json!({ "type": "number" }),
            SchemaKind::Literal(Literal::Bool(_)) => json!({ "type": "boolean" }),
            SchemaKind::Union(members) => self.union(members, args),
        };
        match schema.nullable && out != json!({}) {
            true => json!({ "anyOf": [out, { "type": "null" }] }),
            false => out,
        }
    }

    fn object(&mut self, fields: &[StructField], args: &[Value]) -> Value {
        let mut properties = Map::new();
        let mut required = Vec::new();
        for f in fields {
            let mut schema = self.schema(&f.schema, args);
            if let (Some(doc), Value::Object(s)) = (&f.doc, &mut schema) {
                s.insert("description".into(), json!(doc));
            }
            properties.insert(f.name.clone(), schema);
            if !f.optional {
                required.push(f.name.clone());
            }
        }
        json!({ "type": "object", "properties": properties, "required": required })
    }

    /// A union: of strings, the enumeration of them; of numbers or booleans,
    /// any one; and otherwise any of its members.
    fn union(&mut self, members: &[Schema], args: &[Value]) -> Value {
        let literals = |of: fn(&Literal) -> bool| {
            members
                .iter()
                .all(|m| matches!(&m.kind, SchemaKind::Literal(l) if of(l)) && !m.nullable)
        };
        if literals(|l| matches!(l, Literal::Str(_))) {
            let values: Vec<&str> = members
                .iter()
                .filter_map(|m| match &m.kind {
                    SchemaKind::Literal(Literal::Str(s)) => Some(s.as_str()),
                    _ => None,
                })
                .collect();
            return json!({ "type": "string", "enum": values });
        }
        if literals(|l| matches!(l, Literal::Number(_))) {
            return json!({ "type": "number" });
        }
        if literals(|l| matches!(l, Literal::Bool(_))) {
            return json!({ "type": "boolean" });
        }
        let members: Vec<Value> = members.iter().map(|m| self.schema(m, args)).collect();
        json!({ "anyOf": members })
    }

    /// A use of the named type `ty` with `args`.
    fn reference(&mut self, ty: &TypeRef, args: Vec<Value>) -> Value {
        let Some((&ty, &decl)) = self.types.get_key_value(ty) else {
            return json!({});
        };
        if args.iter().any(|a| depth(a) > MAX_ARG_DEPTH) {
            return json!({});
        }
        let args_json = canonical_json(&Value::Array(args.clone()));
        if args_json.len() > MAX_ARG_LEN {
            return json!({});
        }
        let key = (ty, args_json);
        let name = match self.uses.get(&key) {
            Some(name) => name.clone(),
            None if self.uses.len() >= MAX_SCHEMAS => return json!({}),
            None => {
                let base = self.names[ty].clone();
                let name = match args.is_empty() {
                    true => base,
                    false => {
                        let args: String = args.iter().map(arg_name).collect();
                        self.unique(&format!("{base}{args}"))
                    }
                };
                self.uses.insert(key, name.clone());
                self.todo.push((decl, args, name.clone()));
                name
            }
        };
        json!({ "$ref": format!("#/components/schemas/{name}") })
    }
}

/// How many levels of objects and lists `value` has.
fn depth(value: &Value) -> usize {
    match value {
        Value::Array(items) => 1 + items.iter().map(depth).max().unwrap_or(0),
        Value::Object(fields) => 1 + fields.values().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

/// What a type argument adds to the name of a generic type's use.
fn arg_name(schema: &Value) -> String {
    let capitalized = |s: &str| {
        let mut chars = s.chars();
        match chars.next() {
            Some(c) => c.to_uppercase().chain(chars).collect(),
            None => String::new(),
        }
    };
    if let Some(name) = schema["$ref"].as_str().and_then(|r| r.rsplit('/').next()) {
        return capitalized(name);
    }
    if let Some(first) = schema["anyOf"].as_array().and_then(|m| m.first()) {
        return arg_name(first);
    }
    match schema["type"].as_str() {
        Some("array") => format!("{}List", arg_name(&schema["items"])),
        Some("object") if schema.get("additionalProperties").is_some() => {
            format!("{}Map", arg_name(&schema["additionalProperties"]))
        }
        Some(ty) => capitalized(ty),
        None => "Any".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use encore_apimodel::{
        DEFAULT_BODY_LIMIT, Expose, Handler, Path, Program, ResponseEncoding, Segment, Stream,
    };

    use super::*;

    #[test]
    fn go_constants_reach_named_openapi_schemas() {
        use encore_gotypes::testing::{TestDatabase, TestWorkspace};

        let db = TestDatabase::new();
        let (ws, _) = TestWorkspace::new()
            .file(
                "orders/types.go",
                r#"package orders
type Status string
type Alias = Status
const Open Status = "op" + "en"
const Duplicate Alias = Open
const Closed = Status("closed")
const Other = "unrelated"
type Priority int16
const (
    Low Priority = iota - 1
    _
    High
)
type Mask uint64
const All Mask = 0xffffffffffffffff
type Label string
type OpenInt int
const Known OpenInt = 1
const Unknown OpenInt = len([3]int{})
"#,
            )
            .file(
                "orders/api.go",
                r#"package orders
import (
    "context"
    "framework.encore.dev/v2/api"
)
type Service struct{}
type Order struct { Status Alias; Priority Priority; Mask Mask; Label Label; OpenInt OpenInt }
var API = api.Service[*Service]{Routes: api.Routes[*Service]{
    "/orders.Get": {Handle: api.NoReq((*Service).Get)},
}}
func (s *Service) Get(ctx context.Context) (*Order, error) { return nil, nil }
"#,
            )
            .build(&db);
        let key =
            encore_goapi::ServiceKey::new(&db, "orders".to_string(), "/app/orders".to_string());
        let analysis = encore_goapi::analyze(&db, ws, key);
        assert!(
            analysis.diagnostics.is_empty(),
            "{:?}",
            analysis.diagnostics
        );
        let doc: Value = serde_json::from_str(&document(&analysis.api).unwrap()).unwrap();
        let types = &doc["components"]["schemas"];
        assert_eq!(
            types["Status"],
            json!({"type":"string", "enum":["open", "closed"]})
        );
        assert_eq!(
            types["Priority"],
            json!({"type":"integer", "format":"int32", "enum":[-1, 1]})
        );
        assert_eq!(
            types["Mask"],
            json!({"type":"integer", "format":"uint64", "enum":[u64::MAX]})
        );
        let public = published(&analysis.api, |ep| Some(ep.path.template())).unwrap();
        assert_eq!(public["components"]["schemas"], *types);
        assert_eq!(
            types["OpenInt"],
            json!({"type":"integer", "format":"int64"})
        );
        assert_eq!(types["Label"], json!({"type":"string"}));
        assert_eq!(
            types["Order"]["properties"]["Status"],
            json!({"$ref":"#/components/schemas/Status"})
        );
    }

    fn ty(name: &str) -> TypeRef {
        TypeRef {
            package: "app/users".into(),
            name: name.into(),
        }
    }

    fn reference(name: &str, args: Vec<Schema>) -> Schema {
        Schema::new(SchemaKind::Ref { ty: ty(name), args })
    }

    fn string() -> Schema {
        Schema::new(SchemaKind::String(StringFormat::Plain))
    }

    fn field(name: &str, schema: Schema) -> StructField {
        StructField {
            name: name.into(),
            field: name.into(),
            schema,
            optional: false,
            doc: None,
        }
    }

    fn decl(name: &str, params: &[&str], schema: Schema) -> TypeDecl {
        TypeDecl {
            enum_values: Vec::new(),
            ty: ty(name),
            doc: None,
            type_params: params.iter().map(|p| p.to_string()).collect(),
            schema,
        }
    }

    fn param(name: &str, optional: bool) -> Param {
        Param {
            name: name.into(),
            field: name.into(),
            schema: string(),
            optional,
            doc: None,
        }
    }

    fn endpoint(name: &str, path: &str, methods: &[&str]) -> Endpoint {
        Endpoint {
            name: name.into(),
            handler: Handler::TypeScript {
                module: "users.ts".into(),
                export: name.into(),
            },
            doc: None,
            raw: false,
            sensitive: false,
            expose: Expose::None,
            tags: Default::default(),
            path: encore_apimodel::path::parse(path).unwrap_or(Path {
                segments: vec![Segment::Literal("bad".into())],
            }),
            methods: methods.iter().map(|m| m.to_string()).collect(),
            request: Vec::new(),
            response: Some(ResponseEncoding::empty()),
            body_limit: Some(DEFAULT_BODY_LIMIT),
            stream: None,
        }
    }

    fn request(methods: &[&str], body: Option<Schema>) -> RequestEncoding {
        RequestEncoding {
            methods: methods.iter().map(|m| m.to_string()).collect(),
            path: Vec::new(),
            header: Vec::new(),
            query: Vec::new(),
            cookie: Vec::new(),
            body,
        }
    }

    fn doc(endpoints: Vec<Endpoint>, types: Vec<TypeDecl>) -> Value {
        let api = ServiceApi {
            endpoints,
            types,
            program: Program::None,
        };
        serde_json::from_str(&document(&api).expect("a document")).unwrap()
    }

    #[test]
    fn a_request_is_its_parameters_and_body() {
        let mut ep = endpoint("update", "/users/{id}/{*rest}", &["PATCH", "PUT"]);
        ep.doc = Some("Update updates.".into());
        let mut req = request(&["PATCH", "PUT"], Some(reference("User", vec![])));
        req.path = vec![param("id", false), param("rest", false)];
        req.query = vec![param("dry", true)];
        req.header = vec![param("X-Token", false)];
        req.cookie = vec![param("session", false)];
        ep.request = vec![req];
        ep.response.as_mut().unwrap().body = Some(reference("User", vec![]).nullable());
        ep.response.as_mut().unwrap().header = vec![param("X-Out", true)];
        let d = doc(
            vec![ep],
            vec![decl(
                "User",
                &[],
                Schema::new(SchemaKind::object(vec![field("name", string())])),
            )],
        );
        let op = &d["paths"]["/users/{id}/{*rest}"]["put"];
        assert_eq!(op["operationId"], "update");
        assert_eq!(op["description"], "Update updates.");
        let params: Vec<(&str, &str, bool)> = op["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["name"].as_str().unwrap(),
                    p["in"].as_str().unwrap(),
                    p["required"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            params,
            [
                ("id", "path", true),
                ("rest", "path", true),
                ("dry", "query", false),
                ("X-Token", "header", true),
            ]
        );
        assert_eq!(
            op["requestBody"]["content"]["application/json"]["schema"],
            json!({ "$ref": "#/components/schemas/User" })
        );
        assert_eq!(
            op["responses"]["200"]["content"]["application/json"]["schema"],
            json!({ "anyOf": [{ "$ref": "#/components/schemas/User" }, { "type": "null" }] })
        );
        assert_eq!(
            d["components"]["schemas"]["User"]["required"],
            json!(["name"])
        );
    }

    /// Of the methods an endpoint answers, the request's own.
    #[test]
    fn the_method_is_the_requests() {
        for (methods, has_request, want) in [
            (vec!["GET", "POST"], false, "GET"),
            (vec!["GET", "POST"], true, "POST"),
            (vec!["DELETE", "GET"], true, "GET"),
            (vec!["DELETE"], false, "DELETE"),
            (vec!["HEAD"], false, "HEAD"),
        ] {
            let mut ep = endpoint("e", "/e", &methods);
            if has_request {
                ep.request = vec![request(&methods, None)];
            }
            assert_eq!(client_method(&ep).as_deref(), Some(want), "{methods:?}");
        }
    }

    #[test]
    fn a_generic_type_is_a_schema_per_use() {
        let page = Schema::new(SchemaKind::object(vec![
            field(
                "items",
                Schema::new(SchemaKind::array(Schema::new(SchemaKind::TypeParam(0)))),
            ),
            field(
                "next",
                reference("Page", vec![Schema::new(SchemaKind::TypeParam(0))]).nullable(),
            ),
        ]));
        let mut ep = endpoint("list", "/list", &["GET"]);
        ep.response.as_mut().unwrap().body = Some(Schema::new(SchemaKind::object(vec![
            field("users", reference("Page", vec![reference("User", vec![])])),
            field("names", reference("Page", vec![string()])),
            field("again", reference("Page", vec![string()])),
        ])));
        let d = doc(
            vec![ep],
            vec![
                decl("Page", &["T"], page),
                decl("User", &[], Schema::new(SchemaKind::object(vec![]))),
                // A name a use of Page would take.
                decl("PageString", &[], string()),
            ],
        );
        let schemas = d["components"]["schemas"].as_object().unwrap();
        let mut names: Vec<&str> = schemas.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(names, ["PageString2", "PageUser", "User"]);
        assert_eq!(
            schemas["PageUser"]["properties"]["items"]["items"],
            json!({ "$ref": "#/components/schemas/User" })
        );
        assert_eq!(
            schemas["PageString2"]["properties"]["next"]["anyOf"][0],
            json!({ "$ref": "#/components/schemas/PageString2" })
        );
    }

    /// A type that holds itself with ever other arguments ends somewhere.
    #[test]
    fn a_type_that_never_ends_does() {
        let t = || Schema::new(SchemaKind::TypeParam(0));
        let object = |names: &[&str]| {
            Schema::new(SchemaKind::object(
                names.iter().map(|n| field(n, t())).collect(),
            ))
        };
        let pair = || reference("Pair", vec![t(), t()]);
        for arg in [
            // Ever deeper, ever longer, and a name that doubles.
            Schema::new(SchemaKind::array(t())),
            object(&["a", "b"]),
            pair(),
        ] {
            let grow = Schema::new(SchemaKind::object(vec![field(
                "more",
                reference("Grow", vec![arg.clone()]),
            )]));
            let mut ep = endpoint("grow", "/grow", &["GET"]);
            ep.response.as_mut().unwrap().body = Some(reference("Grow", vec![string()]));
            // `doc` reads it back, as the generators do.
            let d = doc(
                vec![ep],
                vec![
                    decl("Grow", &["T"], grow),
                    decl("Pair", &["A", "B"], string()),
                ],
            );
            let schemas = d["components"]["schemas"].as_object().unwrap();
            assert!(schemas.len() < 100, "{arg:?}: {}", schemas.len());
            assert!(schemas.keys().all(|name| name.len() <= 2 * MAX_ARG_LEN));
        }
    }

    #[test]
    fn schemas_by_kind() {
        let int = |bits, unsigned, stringified| {
            Schema::new(SchemaKind::Int {
                bits,
                unsigned,
                stringified,
            })
        };
        let lit = |l| Schema::new(SchemaKind::Literal(l));
        let mut cx = Schemas::new(&[]);
        for (schema, want) in [
            (
                int(32, false, false),
                json!({"type":"integer","format":"int32"}),
            ),
            (
                int(32, true, false),
                json!({"type":"integer","format":"int64"}),
            ),
            (
                int(64, true, false),
                json!({"type":"integer","format":"uint64"}),
            ),
            (int(64, false, true), json!({"type":"string"})),
            (
                Schema::new(SchemaKind::Bytes { len: Some(4) }),
                json!({"type":"string","format":"byte"}),
            ),
            (Schema::any().nullable(), json!({})),
            (
                string().nullable(),
                json!({"anyOf":[{"type":"string"},{"type":"null"}]}),
            ),
            (
                Schema::new(SchemaKind::Union(vec![
                    lit(Literal::Str("a".into())),
                    lit(Literal::Str("b".into())),
                ])),
                json!({"type":"string","enum":["a","b"]}),
            ),
            (
                Schema::new(SchemaKind::Union(vec![
                    lit(Literal::Number("1".into())),
                    lit(Literal::Number("2".into())),
                ])),
                json!({"type":"number"}),
            ),
            (
                Schema::new(SchemaKind::Union(vec![
                    string(),
                    Schema::new(SchemaKind::Bool),
                ])),
                json!({"anyOf":[{"type":"string"},{"type":"boolean"}]}),
            ),
            (
                Schema::new(SchemaKind::Struct {
                    fields: vec![],
                    additional: Some(Box::new(string())),
                }),
                json!({"type":"object","additionalProperties":{"type":"string"}}),
            ),
            (reference("Unknown", vec![]), json!({})),
        ] {
            assert_eq!(cx.render(&schema), want, "{schema:?}");
        }
    }

    #[test]
    fn a_streams_messages_are_beside_its_handshake() {
        let mut ep = endpoint("chat", "/chat", &["GET"]);
        ep.stream = Some(Stream {
            incoming: Some(string()),
            outgoing: None,
        });
        ep.response.as_mut().unwrap().body = Some(Schema::new(SchemaKind::Bool));
        let d = doc(vec![ep], vec![]);
        let op = &d["paths"]["/chat"]["get"];
        assert_eq!(op["x-encore-stream"], json!({"incoming":{"type":"string"}}));
        assert_eq!(
            op["responses"]["200"]["content"]["application/json"]["schema"],
            json!({"type":"boolean"})
        );
    }

    #[test]
    fn raw_endpoints_have_no_client() {
        let mut ep = endpoint("hook", "/hook", &["POST"]);
        ep.raw = true;
        let api = ServiceApi {
            endpoints: vec![ep],
            ..Default::default()
        };
        assert_eq!(document(&api), None);
    }
}
