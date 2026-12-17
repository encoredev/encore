//! The API framework's model of a service's API (parser ADRs 0010 and 0023):
//! its endpoints, how each one's requests and responses travel on the wire,
//! the named types their schemas refer to, and what Encore needs to generate
//! the program that serves them. The Go analysis (`encore_goapi`) and the
//! TypeScript one (`encore_tsapi`) both produce it; `encore_parser` stores it
//! and renders it as the metadata's `EncoreApi`.
//!
//! Everything here is span-free, so a result compares equal across edits that
//! only move code. The analyses report positions separately.

pub mod path;

use std::collections::BTreeMap;

use serde::Serialize;

/// A service's API, as its code declares it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ServiceApi {
    /// The endpoints, in declaration order: by module (or package), then by
    /// position within it.
    pub endpoints: Vec<Endpoint>,
    /// Every named type the endpoints' schemas refer to, directly or through
    /// other named types, sorted by [`TypeRef`].
    pub types: Vec<TypeDecl>,
    /// What Encore needs to generate the service's program.
    pub program: Program,
}

/// What Encore needs to generate a service's program, by language.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, salsa::Update)]
pub enum Program {
    #[default]
    None,
    TypeScript(TsProgram),
}

/// What a TypeScript service's generated entry imports (ADR 0010).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, salsa::Update)]
pub struct TsProgram {
    /// The service's definition, `index.ts` (or `.js`, `.mts`), as the
    /// workspace names its path, if it has one.
    pub definition: Option<String>,
    /// The modules declaring endpoints, as the workspace names their paths,
    /// sorted.
    pub modules: Vec<String>,
}

/// One endpoint: a Go route declared in `api.Service`, or a TypeScript export
/// initialized with `api()`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Endpoint {
    /// The Endpoint Name: the method's/function's or export's name, or an
    /// explicit override.
    pub name: String,
    /// The code that serves it.
    pub handler: Handler,
    /// The doc comment.
    pub doc: Option<String>,
    /// Whether it takes the HTTP request itself rather than a decoded payload.
    pub raw: bool,
    pub sensitive: bool,
    pub expose: Expose,
    /// Its key/value classification tags (ADR 0023).
    pub tags: BTreeMap<String, String>,
    pub path: Path,
    /// The HTTP methods it answers, uppercase and sorted.
    pub methods: Vec<String>,
    /// How a request is read, one encoding per group of methods that place an
    /// untagged field alike (see the crate docs). Empty for a raw endpoint.
    pub request: Vec<RequestEncoding>,
    /// How a response is written. `None` for a raw endpoint.
    pub response: Option<ResponseEncoding>,
    /// The most bytes a request's body may hold; `None` for no limit.
    /// [`DEFAULT_BODY_LIMIT`] unless the endpoint says otherwise, a raw
    /// endpoint's too, as v1's.
    pub body_limit: Option<u64>,
    /// The messages it streams, for a stream endpoint (parser ADR 0021), whose
    /// `request` is its handshake, a GET's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<Stream>,
}

/// The messages of a stream endpoint, each a JSON value in a WebSocket
/// message. At least one direction has them. One that only takes messages
/// may answer with a response, its `response`'s body, as its last message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Stream {
    /// What a message the client sends is; `None` when it sends none.
    pub incoming: Option<Schema>,
    /// What a message the service sends is; `None` when it sends none.
    pub outgoing: Option<Schema>,
}

/// A request body's limit when an endpoint gives none: 2 MiB, as v1's.
pub const DEFAULT_BODY_LIMIT: u64 = 2 << 20;

/// The code serving an endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub enum Handler {
    /// A Go method.
    Go(GoHandler),
    /// A TypeScript module's export.
    TypeScript {
        /// The module, relative to the service's root, `/`-separated.
        module: String,
        /// The export's name.
        export: String,
    },
}

/// The Go method or function serving an endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct GoHandler {
    /// The package declaring the method or function, as Go names it at runtime
    /// (`reflect.Type.PkgPath`): its import path, or `main` for a command.
    pub package: String,
    /// The receiver's type name, without `*`. Empty for a package-level
    /// stateless function.
    pub receiver: String,
    /// Whether the receiver is a pointer.
    pub pointer: bool,
    /// The method's or function's name.
    pub method: String,
}

impl Handler {
    /// The handler's name, as the metadata's `EndpointDef.handler` records
    /// it: for Go, `<import path>.<Type>.<Method>` (or `<import path>.<Func>`
    /// for a stateless function); for TypeScript, `<module>#<export>`.
    pub fn qualified(&self) -> String {
        match self {
            Handler::Go(h) if h.receiver.is_empty() => format!("{}.{}", h.package, h.method),
            Handler::Go(h) => format!("{}.{}.{}", h.package, h.receiver, h.method),
            Handler::TypeScript { module, export } => format!("{module}#{export}"),
        }
    }

    /// The Go method, for a Go endpoint.
    pub fn go(&self) -> Option<&GoHandler> {
        match self {
            Handler::Go(h) => Some(h),
            Handler::TypeScript { .. } => None,
        }
    }
}

/// Which gateways an endpoint is exposed on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub enum Expose {
    /// Reachable through no gateway.
    None,
    /// A bare `expose`, which names no gateway: refused, as an app has no
    /// default gateway (parser ADR 0020).
    Default,
    /// `expose=a,b`: the named gateways, sorted.
    Gateways(Vec<String>),
}

/// A route's path template.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct Path {
    pub segments: Vec<Segment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub enum Segment {
    Literal(String),
    /// A `{name}` parameter, matching one segment.
    Param(String),
    /// A `{*name}` wildcard, the last segment: the rest of the path, slashes
    /// and all, possibly empty.
    Wildcard(String),
}

impl Path {
    /// The template as written in matchit (and `net/http`) syntax:
    /// `/users/{id}`.
    pub fn template(&self) -> String {
        let mut out = String::new();
        for seg in &self.segments {
            out.push('/');
            match seg {
                Segment::Literal(s) => out.push_str(s),
                Segment::Param(name) => {
                    out.push('{');
                    out.push_str(name);
                    out.push('}');
                }
                Segment::Wildcard(name) => {
                    out.push_str("{*");
                    out.push_str(name);
                    out.push('}');
                }
            }
        }
        if out.is_empty() {
            out.push('/');
        }
        out
    }

    /// The names of the path's parameters, in order, its wildcard's last.
    pub fn params(&self) -> impl Iterator<Item = &str> {
        self.segments.iter().filter_map(|s| match s {
            Segment::Param(name) | Segment::Wildcard(name) => Some(name.as_str()),
            Segment::Literal(_) => None,
        })
    }

    /// Whether `name` is the path's wildcard.
    pub fn is_wildcard(&self, name: &str) -> bool {
        self.segments
            .iter()
            .any(|s| matches!(s, Segment::Wildcard(n) if n == name))
    }
}

/// Where a request's fields travel, for one group of HTTP methods.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct RequestEncoding {
    /// The methods it applies to, uppercase and sorted.
    pub methods: Vec<String>,
    /// The path parameters, in the order the path names them.
    pub path: Vec<Param>,
    pub header: Vec<Param>,
    pub query: Vec<Param>,
    pub cookie: Vec<Param>,
    /// The JSON body. The request's own type when every field of it travels
    /// in the body, a struct of the fields that do otherwise; `None` when no
    /// field does.
    pub body: Option<Schema>,
}

/// Where a response's fields travel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ResponseEncoding {
    pub header: Vec<Param>,
    /// Fields set as cookies (`Set-Cookie`). A field's schema is its value's,
    /// or the cookie with its options (`CookieWithOptions`, `http.Cookie`).
    pub cookie: Vec<Param>,
    /// The field whose value is the response's status code, if any: Go's
    /// `encore:"httpstatus"`, TypeScript's `HttpStatus`. Its name is the
    /// source field's.
    pub status: Option<String>,
    /// The JSON body, as for a request. `None` when the endpoint returns no
    /// response, or no field of it travels in the body.
    pub body: Option<Schema>,
}

impl ResponseEncoding {
    /// A response of no fields: no headers, cookies, status code or body.
    pub fn empty() -> Self {
        ResponseEncoding {
            header: Vec::new(),
            cookie: Vec::new(),
            status: None,
            body: None,
        }
    }
}

/// A field travelling outside the body: a path parameter, a header, a query
/// parameter or a cookie.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Param {
    /// Its name on the wire.
    pub name: String,
    /// The field's name in the source: the Go field's, or the TypeScript
    /// property's.
    pub field: String,
    pub schema: Schema,
    /// Whether a request may leave it out. Path parameters never may.
    pub optional: bool,
    /// The field's doc comment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

/// A type, as JSON or a request parameter carries it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct Schema {
    pub kind: SchemaKind,
    /// Whether `null` is valid too: a pointer's, or `T | null`'s.
    pub nullable: bool,
    /// Whether the value is sensitive in recorded traffic.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub sensitive: bool,
    /// What a value must satisfy beyond its type, every rule of it:
    /// TypeScript's validation markers (`MinLen<1>`). Empty for none.
    pub rules: Vec<Rule>,
}

impl Schema {
    pub fn new(kind: SchemaKind) -> Self {
        Schema {
            kind,
            nullable: false,
            sensitive: false,
            rules: Vec::new(),
        }
    }

    pub fn any() -> Self {
        Schema::new(SchemaKind::Any)
    }

    pub fn with_sensitivity(mut self, sensitive: bool) -> Self {
        self.sensitive |= sensitive;
        self
    }

    pub fn nullable(mut self) -> Self {
        self.nullable = true;
        self
    }
}

/// A value constraint, as a validation marker states it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub enum Rule {
    /// A number's bounds, as written (`Min<0.5>` is `"0.5"`), so the model
    /// stays comparable.
    Min(String),
    Max(String),
    /// A string's length bounds, in characters, or an array's, in elements.
    MinLen(u64),
    MaxLen(u64),
    StartsWith(String),
    EndsWith(String),
    /// A regular expression the string matches.
    MatchesRegexp(String),
    IsEmail,
    IsUrl,
    /// Any one of the alternatives, each every rule of it: markers joined
    /// with `|` (`IsEmail | IsURL`, `MaxLen<3> | (MinLen<10> & IsEmail)`).
    AnyOf(Vec<Vec<Rule>>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub enum SchemaKind {
    String(StringFormat),
    Bool,
    Int {
        /// 8, 16, 32 or 64.
        bits: u8,
        unsigned: bool,
        /// Whether the number travels inside a JSON string: a Go field
        /// tagged `json:",string"`.
        stringified: bool,
    },
    Float {
        /// 32 or 64.
        bits: u8,
        /// As for [`SchemaKind::Int`].
        stringified: bool,
    },
    /// Binary data as base64 text (RFC 4648, section 4): a Go `[]byte`, or
    /// a `[N]byte`, which holds exactly `len` bytes.
    Bytes {
        len: Option<u64>,
    },
    /// Any JSON value: an interface, or a type that encodes itself.
    Any,
    /// A JSON object of the listed members. `additional`, when set, is the
    /// schema of every other member's value: a Go struct's embedded
    /// fallback (`map[string]T`, or `jsontext.Value` for any value).
    Struct {
        fields: Vec<StructField>,
        additional: Option<Box<Schema>>,
    },
    /// A JSON array; `len`, when set, is its exact length (a Go array's).
    Array {
        items: Box<Schema>,
        len: Option<u64>,
    },
    Map {
        key: Box<Schema>,
        value: Box<Schema>,
    },
    /// A named type, with its type arguments.
    Ref {
        ty: TypeRef,
        args: Vec<Schema>,
    },
    /// The enclosing [`TypeDecl`]'s type parameter, by index.
    TypeParam(u32),
    /// One constant: a TypeScript literal type.
    Literal(Literal),
    /// Any of several: a TypeScript union (`null` aside, which is
    /// [`Schema::nullable`]).
    Union(Vec<Schema>),
}

impl SchemaKind {
    /// A JSON object of `fields` and no others.
    pub fn object(fields: Vec<StructField>) -> Self {
        SchemaKind::Struct {
            fields,
            additional: None,
        }
    }

    /// A JSON array of `items`, of any length.
    pub fn array(items: Schema) -> Self {
        SchemaKind::Array {
            items: Box::new(items),
            len: None,
        }
    }
}

/// A literal type's value.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub enum Literal {
    Str(String),
    /// A number, as written, so the model stays comparable.
    Number(String),
    Bool(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub enum StringFormat {
    Plain,
    /// RFC 3339: a Go `time.Time`, a TypeScript `Date`.
    DateTime,
    /// A UUID: `github.com/google/uuid`'s.
    Uuid,
}

/// One member of a JSON object.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct StructField {
    /// Its JSON name.
    pub name: String,
    /// The field's name in the source: the Go field's, or the TypeScript
    /// property's.
    pub field: String,
    pub schema: Schema,
    /// Whether it may be absent: `omitzero` or `omitempty` in Go (`omitempty`
    /// only on a type that can encode as an empty JSON value), or a member of
    /// an embedded struct pointer, absent when it is nil; `?` in TypeScript.
    pub optional: bool,
    /// The field's doc comment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
}

/// The identity of a named type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, salsa::Update)]
pub struct TypeRef {
    /// Where it is declared: its Go package's import path, or its TypeScript
    /// module's path relative to the app.
    pub package: String,
    pub name: String,
}

/// Names for the schemas in one document or generated entry. Types in
/// different modules can have the same name, but their references share
/// a namespace. Assign names in declaration order, starting at suffix 2.
#[derive(Default)]
pub struct SchemaNames {
    // Every assigned name is also a possible base. Remember the next
    // suffix to try so repeated names don't rescan all earlier suffixes.
    next: BTreeMap<String, usize>,
}

impl SchemaNames {
    pub fn unique(&mut self, base: &str) -> String {
        let mut name = base.to_owned();
        while self.next.contains_key(&name) {
            // Always increment the original base, even if a type named
            // e.g. Request2 has already taken the next candidate.
            let n = self.next.get_mut(base).expect("base is taken");
            name = format!("{base}{n}");
            *n += 1;
        }
        self.next.insert(name.clone(), 2);
        name
    }
}

/// A named type an endpoint's schemas refer to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct TypeDecl {
    pub ty: TypeRef,
    pub doc: Option<String>,
    /// Its type parameters' names, for a generic type.
    pub type_params: Vec<String>,
    /// Its definition, with [`SchemaKind::TypeParam`] for its parameters.
    pub schema: Schema,
}

/// An analysis of one service: its API, where its endpoints are, and what is
/// wrong with them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Analysis {
    pub api: ServiceApi,
    /// Where each endpoint of [`ServiceApi::endpoints`] is declared: its
    /// method's or export's name. Parallel to it.
    pub locations: Vec<Location>,
    pub diagnostics: Vec<Diagnostic>,
}

/// A range in a file of the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct Location {
    /// The workspace file's id, as the parser numbers files.
    pub file_id: u32,
    /// Byte offsets, file-local.
    pub start: u32,
    pub end: u32,
}

/// A problem with an endpoint. Every one is an error: an endpoint with one is
/// left out of the API.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct Diagnostic {
    pub location: Location,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::SchemaNames;

    #[test]
    fn schema_names_share_one_namespace_with_numbered_types() {
        let mut names = SchemaNames::default();
        let assigned = ["T", "T2", "T", "T4", "T", "T3", "T2", "T"].map(|name| names.unique(name));
        assert_eq!(assigned, ["T", "T2", "T3", "T4", "T5", "T32", "T22", "T6"]);
    }
}
