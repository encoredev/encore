//! Parsed API specs and the endpoints extracted from them.
//!
//! A service's `api` config entries ([`super::ApiEntry`]) declare *where* its
//! specs live; the types here are the parse *results*: the lossless spec
//! content destined for the meta proto's `TypeSet`, and the lossy
//! [`ExtractedEndpoint`] inventory destined for `Service.endpoints`. Client
//! generation reads only the content; uniform consumers (dashboards, traces)
//! read only the inventory. See `docs/adr/0001-native-api-spec-storage.md`.
//!
//! Everything here is span-free: a spec's identity is its service + entry
//! index, never a byte offset.

use serde::Serialize;

/// The parse results for one service's `api` config entries, parallel to the
/// service's [`super::Service::api`] list (position = declaration identity).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ServiceApi {
    /// The owning service's name.
    pub service: String,
    /// One output per config entry, in config order.
    pub specs: Vec<SpecOutput>,
}

/// The parse result for a single `api` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct SpecOutput {
    /// The lossless spec content, or `None` when the referenced file is
    /// missing or failed to parse (a diagnostic has been emitted either way).
    pub content: Option<SpecContent>,
    /// The endpoints extracted from this spec (empty when `content` is None).
    pub endpoints: Vec<ExtractedEndpoint>,
    /// Request and response headers by OpenAPI operation, for gateway CORS.
    #[serde(skip)]
    pub openapi_headers: Option<crate::cors_headers::OpenApiHeaders>,
}

/// The lossless content of one parsed API spec, in its native form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub enum SpecContent {
    /// An OpenAPI 3.x document, normalized to canonical JSON text
    /// (sorted object keys, compact separators).
    OpenApi {
        json: String,
        /// The spec file's path, as known to the workspace.
        file: String,
    },
    /// A GraphQL SDL type-system document, stored verbatim.
    GraphQl {
        sdl: String,
        /// The schema file's path, as known to the workspace.
        file: String,
    },
    /// One gRPC entry's compiled protobuf descriptors.
    Grpc {
        /// The full compiled `google.protobuf.FileDescriptorSet`, encoded.
        /// Kept encoded so `ir` needs no protobuf types; `to_proto` decodes
        /// it into the meta message.
        descriptor_set: Vec<u8>,
        /// The entry's proto root directory, as known to the workspace.
        root_dir: String,
        /// The fully-qualified names of the exposed gRPC services, resolved
        /// (config's `services` list, or the gRPC services defined under the
        /// entry's own proto root when omitted). Sorted.
        services: Vec<String>,
    },
    /// Endpoints declared in code with Encore's API framework (ADRs 0010, 0023):
    /// typed, with the named types their schemas refer to. Unlike a spec
    /// document's, the extracted inventory of these is not lossy about
    /// anything a route needs; the types are what this adds.
    Encore(encore_apimodel::ServiceApi),
}

/// One endpoint extracted from an API spec: the lossy, protocol-neutral
/// inventory entry (name + route + protocol encoding), never the types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ExtractedEndpoint {
    /// The endpoint's name, unique within the service (OpenAPI `operationId`,
    /// GraphQL entry `name`, gRPC `pkg.Service.Method`).
    pub name: String,
    /// Doc text (OpenAPI `summary`/`description`, gRPC leading comments).
    pub doc: Option<String>,
    /// OpenAPI operation `tags`; empty otherwise.
    pub tags: Vec<String>,
    /// Encore key/value classification tags declared on an API framework
    /// endpoint (ADR 0023). Empty for non-framework specs.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub kv_tags: super::Tags,
    /// Whether this is a raw HTTP framework endpoint.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub raw: bool,
    /// Whether this is a streaming (WebSocket) framework endpoint.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    /// The index of the `api` config entry this endpoint came from.
    pub spec_index: u32,
    /// The gateways the endpoint is exposed on (sorted): those with a route
    /// whose `dst` takes some of its requests (parser ADR 0020). Empty means
    /// not reachable through any gateway. Resolved from the app's expose
    /// rules by [`service_api`](crate::queries::service_api); extraction,
    /// per file, leaves it empty.
    pub exposed_on: Vec<String>,
    /// Where on each of [`exposed_on`](Self::exposed_on) the endpoint is,
    /// in the same order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exposed: Vec<Exposed>,
    pub encoding: EndpointEncoding,
    /// Whether the endpoint is a Sensitive Endpoint: marked by its spec
    /// (`(encore.sensitive)` on a gRPC method) or by its
    /// `api` entry (`"sensitive": true` on an `http` entry).
    pub sensitive: bool,
    /// Where the endpoint's Sensitive Values sit. `None` when it has none,
    /// and for a Sensitive Endpoint, which records no values at all.
    pub redaction: Option<Redaction>,
    /// For an endpoint written with Encore's API framework, the code serving
    /// it, which the service's program binds its handlers by: in Go,
    /// `<import path>.<Type>.<Method>` (`main` for a command's package).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handler: Option<String>,
    /// For an endpoint written with Encore's API framework, the most bytes a
    /// request's body may hold, which its program enforces; `None` for no
    /// limit, and for every other endpoint, whose body its own code reads.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_limit: Option<u64>,
}

/// Where an endpoint is on a gateway it is exposed on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Exposed {
    pub gateway: String,
    /// The template the gateway takes its requests at: its own, unless a
    /// rewrite routes to it, which runs the rewrite backwards. `None` when
    /// that can't be told, as when the route takes only part of it
    /// (`/users/me` of `/users/{id}`), or a rewrite's `src` binds a
    /// parameter its `dst` doesn't use: then it is left out of the
    /// gateway's client.
    pub path: Option<String>,
}

/// Where an endpoint's Sensitive Values sit, in its spec's terms: what its
/// routes' redaction rules are derived from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub enum Redaction {
    /// Paths into a gRPC method's request and response messages, each sorted
    /// with none under another ([`ProtoFieldPath::normalize`]).
    Protobuf {
        request: Vec<ProtoFieldPath>,
        response: Vec<ProtoFieldPath>,
    },
    /// An OpenAPI operation's: paths into its JSON bodies, and the
    /// parameters holding Sensitive Values. An endpoint written with Encore's
    /// API framework locates its own the same way, from the fields its types
    /// mark.
    OpenApi(OpenApiRedaction),
}

/// Where an OpenAPI operation's Sensitive Values sit: the locations its
/// document marks, never their types.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, salsa::Update)]
pub struct OpenApiRedaction {
    /// Paths into the request body, sorted, none under another
    /// ([`JsonFieldPath::normalize`]).
    pub request_body: Vec<JsonFieldPath>,
    /// Paths into the response body, the union over every response.
    pub response_body: Vec<JsonFieldPath>,
    /// Header names, lowercase, sorted.
    pub request_headers: Vec<String>,
    pub response_headers: Vec<String>,
    /// Query parameter names, sorted.
    pub query: Vec<String>,
    /// Path parameter names, as the path template names them, sorted.
    pub path_params: Vec<String>,
    /// Cookie names, sorted.
    pub cookies: Vec<String>,
    /// The request body's form fields (`application/x-www-form-urlencoded`)
    /// holding a Sensitive Value anywhere, sorted; none when it takes no
    /// form.
    pub request_form: Option<Vec<String>>,
    /// The response body's, the union over every response.
    pub response_form: Option<Vec<String>>,
    /// Whether the entire form is sensitive, including its field names.
    pub request_form_whole: bool,
    pub response_form_whole: bool,
    /// A media type holds Sensitive Values whose body rules cannot be derived.
    pub omit_request_body: bool,
    pub omit_response_body: bool,
    /// Whether the request body, and a response, take JSON.
    pub request_json: bool,
    pub response_json: bool,
}

impl OpenApiRedaction {
    /// `Some(self)` unless it locates nothing.
    pub fn non_empty(self) -> Option<Self> {
        let none = |form: &Option<Vec<String>>| form.as_ref().is_none_or(Vec::is_empty);
        let locates = self.omit_request_body
            || self.omit_response_body
            || self.request_form_whole
            || self.response_form_whole
            || !self.request_body.is_empty()
            || !self.response_body.is_empty()
            || !none(&self.request_form)
            || !none(&self.response_form)
            || !self.request_headers.is_empty()
            || !self.response_headers.is_empty()
            || !self.query.is_empty()
            || !self.path_params.is_empty()
            || !self.cookies.is_empty();
        locates.then_some(self)
    }
}

/// Where one Sensitive Value sits in a JSON document, from its root: the
/// object keys and array elements stepped through, the last one's value
/// redacted whole; the empty path is the whole document.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, salsa::Update)]
pub struct JsonFieldPath {
    pub steps: Vec<JsonStep>,
}

/// One step of a [`JsonFieldPath`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, salsa::Update)]
pub enum JsonStep {
    /// The value under this key, matched exactly.
    Key(String),
    /// The value under any key: a map's.
    AnyKey,
    /// Every member name.
    MapKey,
    /// Every element of an array.
    AnyIndex,
}

impl JsonFieldPath {
    /// Sorts `paths` and drops each one another covers: one that has another
    /// as its prefix, or a duplicate.
    pub fn normalize(paths: &mut Vec<JsonFieldPath>) {
        paths.sort();
        paths.dedup();
        // Sorted, a path's prefixes precede it.
        let mut kept: Vec<JsonFieldPath> = Vec::with_capacity(paths.len());
        for path in paths.drain(..) {
            if !kept.iter().any(|k| path.steps.starts_with(&k.steps)) {
                kept.push(path);
            }
        }
        *paths = kept;
    }
}

/// Where one Sensitive Value sits in a protobuf message, from its root: the
/// fields stepped through, the last one's value redacted whole. A repeated
/// field adds no step.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, salsa::Update)]
pub struct ProtoFieldPath {
    pub fields: Vec<ProtoField>,
}

/// One step of a [`ProtoFieldPath`]: by number in the binary format, by
/// `json_name` or `name` in proto JSON.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, salsa::Update)]
pub struct ProtoField {
    /// Its tag in the binary format.
    pub number: i32,
    /// Its name; proto JSON accepts it besides `json_name`.
    pub name: String,
    /// Its proto JSON key.
    pub json_name: String,
    /// Its type, as far as redacting it needs: a runtime config `FieldType`
    /// number.
    pub field_type: i32,
    /// For a map field, the type of its values; `None` for any other. A
    /// step followed by others steps into every value; as the last, the
    /// whole map is redacted.
    pub value_type: Option<i32>,
    /// Whether it is repeated, not a map: in proto JSON, an array, each of
    /// whose elements a step selects. The binary format repeats the field.
    pub repeated: bool,
}

impl ProtoFieldPath {
    /// Whether `self` covers `other`: redacting `self` redacts `other`.
    /// Every step of `self` but its last is one of `other`'s, and its last
    /// names the field `other` steps through next, which it redacts whole.
    fn covers(&self, other: &ProtoFieldPath) -> bool {
        let Some((last, steps)) = self.fields.split_last() else {
            return true;
        };
        if other.fields.len() <= steps.len() {
            return false;
        }
        steps.iter().zip(&other.fields).all(|(a, b)| a == b)
            && last.number == other.fields[steps.len()].number
    }

    /// Sorts `paths` and drops each one another covers, duplicates
    /// included.
    pub fn normalize(paths: &mut Vec<ProtoFieldPath>) {
        paths.sort();
        paths.dedup();
        // Sorted, a path precedes every path it covers: a field redacted
        // whole sorts before steps through it.
        let mut kept: Vec<ProtoFieldPath> = Vec::with_capacity(paths.len());
        for path in paths.drain(..) {
            if !kept.iter().any(|k| k.covers(&path)) {
                kept.push(path);
            }
        }
        *paths = kept;
    }
}

/// The protocol-specific route of an extracted endpoint. Mirrors the meta
/// proto's `Endpoint.encoding` oneof, restricted to what extraction produces:
/// OpenAPI operations are *raw* HTTP by design — presenting a lossy typed
/// encoding would read as authoritative to the gateway/runtime (see the ADR).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub enum EndpointEncoding {
    RawHttp {
        /// Uppercase HTTP methods, sorted.
        methods: Vec<String>,
        path: HttpPath,
    },
    Grpc {
        /// The request path, `/pkg.Service/Method`.
        path: String,
        /// Fully-qualified request/response message names (no leading dot).
        request_type: String,
        response_type: String,
        stream_in: bool,
        stream_out: bool,
    },
    GraphQl {
        path: HttpPath,
    },
    /// A passthrough subtree: everything at or below `prefix`, for the listed
    /// methods, goes to the service untouched. The only encoding that is not a
    /// single route — a gateway expands it to the prefix itself plus a
    /// catch-all beneath it.
    Http {
        /// The mount prefix, always starting with `/`.
        prefix: String,
        /// Uppercase HTTP methods, sorted.
        methods: Vec<String>,
    },
}

/// The methods a GraphQL mount claims: it owns its path for every one of them.
/// A superset of what extraction produces for the other protocols, so a
/// route-conflict check sees any overlap.
pub const GRAPHQL_METHODS: &[&str] = &[
    "GET", "PUT", "POST", "DELETE", "OPTIONS", "HEAD", "PATCH", "TRACE",
];

/// What an endpoint claims in a route table: the methods it answers and the
/// `matchit` template it occupies.
///
/// The route-conflict checks and the gateway's router all read it from here,
/// so they cannot disagree about what an endpoint claims.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointRoute<'a> {
    /// Uppercase HTTP methods.
    pub methods: Vec<&'a str>,
    /// The template the endpoint occupies. For a passthrough it is the
    /// catch-all over the whole subtree, which also subsumes the mount point —
    /// what a conflict check needs.
    pub template: String,
    /// A passthrough's mount prefix, without a trailing slash.
    pub passthrough_prefix: Option<&'a str>,
}

impl EndpointEncoding {
    /// What this endpoint claims in a route table.
    pub fn route(&self) -> EndpointRoute<'_> {
        match self {
            EndpointEncoding::RawHttp { methods, path } => EndpointRoute {
                methods: methods.iter().map(String::as_str).collect(),
                template: path.to_template(),
                passthrough_prefix: None,
            },
            // gRPC requests are always POST (over h2), on a fully literal path.
            EndpointEncoding::Grpc { path, .. } => EndpointRoute {
                methods: vec!["POST"],
                template: path.clone(),
                passthrough_prefix: None,
            },
            // A GraphQL mount owns its path for every method.
            EndpointEncoding::GraphQl { path } => EndpointRoute {
                methods: GRAPHQL_METHODS.to_vec(),
                template: path.to_template(),
                passthrough_prefix: None,
            },
            EndpointEncoding::Http { prefix, methods } => {
                let prefix = prefix.trim_end_matches('/');
                EndpointRoute {
                    methods: methods.iter().map(String::as_str).collect(),
                    template: format!("{prefix}/{{*rest}}"),
                    passthrough_prefix: Some(prefix),
                }
            }
        }
    }
}

impl EndpointRoute<'_> {
    /// The templates a route table records for the endpoint.
    ///
    /// A passthrough records its mount point as well as the catch-all beneath
    /// it, since the catch-all does not cover the prefix itself. The other
    /// variants a request may take — a trailing slash, the empty remainder of
    /// a catch-all — are the router's to derive from each template.
    pub fn router_paths(&self) -> Vec<String> {
        match self.passthrough_prefix {
            // The root's mount point is its catch-all's empty remainder.
            Some("") => vec![self.template.clone()],
            Some(prefix) => vec![prefix.to_string(), self.template.clone()],
            None => vec![self.template.clone()],
        }
    }
}

/// `template` with its parameters named by position and its catch-all named
/// `rest`: `/users/{id}/posts/{*path}` becomes `/users/{p0}/posts/{*rest}`.
///
/// Parameter names are not part of a route, so two templates that differ only
/// in them claim the same requests. The gateway's router normalises the same
/// way before it groups routes, so the parser's conflict checks and the
/// gateway agree on which templates are one route.
pub fn normalize_template(template: &str) -> String {
    let mut params = 0;
    template
        .split('/')
        .map(|seg| {
            if seg.starts_with("{*") && seg.ends_with('}') {
                "{*rest}".to_string()
            } else if seg.starts_with('{') && !seg.starts_with("{{") && seg.ends_with('}') {
                params += 1;
                format!("{{p{}}}", params - 1)
            } else {
                seg.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// An HTTP path template as a list of segments. OpenAPI templates only have
/// whole-segment literals and parameters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct HttpPath {
    pub segments: Vec<PathSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub enum PathSegment {
    Literal(String),
    /// A `{name}` template parameter (whole segment).
    Param(String),
    /// A `{*name}` wildcard, the last segment: the rest of the path.
    Wildcard(String),
}

impl HttpPath {
    /// Renders the path as a [`matchit`] template, e.g. `/users/{id}`.
    ///
    /// `matchit` is the router the gateway and every route-conflict check use, so
    /// this is the one spelling of a path they all agree on.
    pub fn to_template(&self) -> String {
        let mut out = String::new();
        for seg in &self.segments {
            out.push('/');
            match seg {
                PathSegment::Literal(s) => out.push_str(s),
                PathSegment::Param(name) => {
                    out.push('{');
                    out.push_str(name);
                    out.push('}');
                }
                PathSegment::Wildcard(name) => {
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
}
