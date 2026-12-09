//! The clients each consumer has: what the daemon generates them from (ADR
//! 0019). The parser resolves each service's `clients` list, each suite's
//! `clients` and `gateways`, and each frontend's `gateways` into the
//! surfaces of the services they call; turning a surface into files is the
//! daemon's (`encore_cli::daemon::clients`), which may run programs Encore
//! installs, as no parser query may.
//!
//! Span-free like the rest of the ir: a client's identity is (consumer,
//! target service), and an [`Anchor`] only says where a problem generating
//! it is reported.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

use serde::{Deserialize, Serialize};

use super::{ServiceLang, SourceRange, SpecContent};

/// One client-authored GraphQL operation document (`.graphql` / `.gql` file)
/// compiled against a target service's GraphQL schema.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, salsa::Update)]
pub struct GraphQlDocument {
    /// Path relative to the consumer's root directory (used in diagnostics).
    pub path: String,
    /// Raw `.graphql` source text.
    pub source: String,
}

/// GraphQL query file patterns declared for one target service in a consumer's
/// `clients` entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
pub enum ClientGraphQl {
    /// Shorthand: binds to the target service's sole GraphQL API.
    Single(Vec<String>),
    /// Explicit map keyed by the target service's GraphQL API entry `name`.
    ByApi(BTreeMap<String, Vec<String>>),
}

impl ClientGraphQl {
    /// Iterates every pattern string in this config (in deterministic order).
    pub fn all_patterns(&self) -> Vec<&str> {
        match self {
            ClientGraphQl::Single(pats) => pats.iter().map(String::as_str).collect(),
            ClientGraphQl::ByApi(map) => map
                .values()
                .flat_map(|v| v.iter().map(String::as_str))
                .collect(),
        }
    }
}

/// GraphQL query file patterns declared for one gateway in a frontend or
/// suite's `gateways` entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, salsa::Update)]
pub enum GatewayGraphQl {
    /// Shorthand: binds to the sole GraphQL API exposed on the gateway.
    Single(Vec<String>),
    /// Explicit map keyed by target service name.
    ByService(BTreeMap<String, ClientGraphQl>),
}

impl GatewayGraphQl {
    /// Iterates every pattern string in this config (in deterministic order).
    pub fn all_patterns(&self) -> Vec<&str> {
        match self {
            GatewayGraphQl::Single(pats) => pats.iter().map(String::as_str).collect(),
            GatewayGraphQl::ByService(map) => {
                map.values().flat_map(ClientGraphQl::all_patterns).collect()
            }
        }
    }
}

/// The client-facing surface of one service: exactly what client generation
/// consumes and nothing else. A separate value from [`super::ServiceApi`] so
/// that generated clients only change when this surface actually changes —
/// edits to a target's endpoints inventory, build config, or frontend
/// section back-date here and stop propagating.
///
/// It hashes (as the daemon's cache of generated clients and the
/// consumers' build fingerprints key on it) by what generation reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ClientSurface {
    /// The target service's name.
    pub service: String,
    /// One entry per `api` config entry whose spec parsed, in config order
    /// (a failed spec is diagnosed at parse and simply absent here).
    pub specs: Vec<ClientSpec>,
}

/// One spec of a target service, ready for client generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ClientSpec {
    /// The `api` config entry's position (the declaration's identity).
    pub spec_index: u32,
    /// The `api` entry's name, which its client is named after.
    pub name: String,
    /// The spec, never [`SpecContent::Encore`]: framework endpoints are the
    /// document of them ([`crate::apispec::framework`], ADR 0022). A gRPC entry's descriptor set
    /// keeps the source info of the app's own files, for the comments a
    /// protoc plugin generates from it.
    pub content: SpecContent,
    /// Whether the spec is the service's framework endpoints, which no `api`
    /// entry declares: its name is [`FRAMEWORK_API`].
    pub framework: bool,
    /// The mount path for GraphQL entries (`path` in the config, default
    /// `/graphql`; in a gateway's surface, its path on the gateway); `None`
    /// for other spec kinds.
    pub graphql_path: Option<String>,
    /// Client-authored `.graphql` operation documents compiled against this
    /// GraphQL schema (empty for non-GraphQL specs or execute-only clients).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub graphql_documents: Vec<GraphQlDocument>,
    /// In a gateway's surface, the gRPC methods exposed on it, by
    /// fully-qualified name (`shop.v1.ProductService.List`), sorted. `None`
    /// for every method, and for other spec kinds.
    pub grpc_methods: Option<Vec<String>>,
}

/// The name of the client of a service's framework endpoints, among those of
/// its `api` entries.
pub const FRAMEWORK_API: &str = "api";

impl Hash for ClientSurface {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.service.hash(state);
        self.specs.len().hash(state);
        for spec in &self.specs {
            spec.hash(state);
        }
    }
}

impl Hash for ClientSpec {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.spec_index.hash(state);
        self.name.hash(state);
        self.framework.hash(state);
        self.graphql_path.hash(state);
        self.graphql_documents.hash(state);
        self.grpc_methods.hash(state);
        // Every field generation reads; not where the spec is.
        match &self.content {
            SpecContent::OpenApi { json, .. } => (0u8, json).hash(state),
            SpecContent::GraphQl { sdl, .. } => (1u8, sdl).hash(state),
            SpecContent::Grpc {
                descriptor_set,
                services,
                ..
            } => (2u8, descriptor_set, services).hash(state),
            // Left out of a surface.
            SpecContent::Encore(_) => 3u8.hash(state),
        }
    }
}

/// Where a problem generating a client is reported: a service's or suite's
/// config file, whole, as the parser anchors a diagnostic there. It carries
/// the file's path and text so that the daemon can render the problem as a
/// diagnostic without the parse's files.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct Anchor {
    pub range: SourceRange,
    /// The file's path, as known to the workspace.
    pub path: String,
    #[serde(skip)]
    pub text: String,
}

/// A client a consumer has of one service: its surface, and the anchor its
/// problems are reported at — the target's config, since the fix (the spec)
/// is there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ClientTarget {
    pub surface: ClientSurface,
    pub anchor: Anchor,
}

/// The clients of one consumer service: one per service its `clients` list
/// names that has a surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct ServiceClients {
    /// The consumer service's name.
    pub service: String,
    /// The consumer's language — the language the clients are generated in.
    pub lang: ServiceLang,
    /// The consumer's config, where a problem of its clients together (two
    /// of them that would be one file) is reported.
    pub anchor: Anchor,
    pub clients: Vec<ClientTarget>,
    /// A Go consumer's `encore_gen` directory as its module imports it: the
    /// module's path, then where the consumer is in the module
    /// (`example.com/orders/encore_gen`). A Go gRPC client imports the
    /// packages of its messages under it. `None` for a consumer of another
    /// language, or in no module of the workspace.
    pub go_gen_import_path: Option<String>,
}

/// The clients of one system test suite: what the daemon generates into
/// `<root_dir>/encore_gen/`, as it does a service's clients and a
/// frontend's Gateway Clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct SuiteClients {
    /// The suite's name.
    pub suite: String,
    /// The suite's root directory.
    pub root_dir: String,
    /// The suite's language — the language the service clients are in.
    pub lang: ServiceLang,
    /// The suite's config.
    pub anchor: Anchor,
    /// A client per service the suite has one for.
    pub clients: Vec<ClientTarget>,
    /// A Go suite's `encore_gen` directory as its module imports it: the
    /// module's path, then where the suite is in the module
    /// (`example.com/orders/encore_gen`). A Go gRPC client imports the
    /// packages of its messages under it. `None` for a suite of another
    /// language, or in no module of the workspace.
    pub go_gen_import_path: Option<String>,
    /// A Gateway Client per gateway the suite has one for: a TypeScript
    /// suite's only, generated with a suite's defaults.
    pub gateways: Vec<GatewaySurface>,
}

/// What one gateway's client is generated from, shared by every frontend
/// and suite consuming the gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct GatewaySurface {
    pub gateway: String,
    /// The services with something exposed on the gateway, sorted by name,
    /// each surface as the gateway sees it ([`crate::clients::gateway_surface`]):
    /// only what it exposes, at its paths there. Empty when there are none:
    /// the client then has no file.
    pub services: Vec<ClientTarget>,
}

/// The Gateway Clients one frontend consumes: what the daemon generates
/// into `<root_dir>/encore_gen/gateway/`. One entry per frontend (file-
/// declared or frontend-hosting service) with a non-empty `gateways` list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, salsa::Update)]
pub struct FrontendGatewayClients {
    /// The frontend's name (the hosting service's name when service-hosted).
    pub frontend: String,
    /// The frontend's root directory (the service root when service-hosted).
    pub root_dir: String,
    /// Per declared gateway, in the declaration's (sorted) order.
    pub gateways: Vec<GatewaySurface>,
}
