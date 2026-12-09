//! Type-safe client generation for service-to-service calls.
//!
//! The Rust counterpart of Go's `pkg/clientgen`, operating on the native API
//! spec forms the parser stores (encore_parser ADR 0001): a canonical-JSON
//! OpenAPI 3.x document, a verbatim GraphQL SDL schema, or a compiled
//! protobuf `FileDescriptorSet`. Given one spec and a target language,
//! [`generate`] produces the source files of a typed client for calling the
//! service that declared the spec.
//!
//! Which client library the generated code builds on is configurable per
//! spec kind through [`Options`]; the defaults are Connect-RPC's libraries
//! for gRPC, speaking the gRPC protocol (tonic for Rust, which has no Connect
//! implementation), and self-contained clients over each language's standard
//! HTTP stack for OpenAPI and GraphQL.
//!
//! Generation is the daemon's, not the parser's (encore_parser ADR 0019):
//! the parser computes each consumer's client surfaces, and the daemon turns
//! them into files with this crate (`encore_cli::daemon::clients`). A
//! generator that needs one of protobuf's own generators, a protoc plugin,
//! asks for its files through [`plugin::run`], with the [`plugin::Plugins`]
//! it is given by [`generate_with`]: the daemon's installs and runs the
//! plugin components, tests' run plugins staged at a path.

pub use encore_api_annotations as annotations;
mod emit;
mod error;
pub mod gateway;
mod graphql;
mod grpc;
mod openapi;
pub mod plugin;

pub use error::Error;

/// The language a client is generated in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Go,
    TypeScript,
    Rust,
    Python,
}

impl std::fmt::Display for Lang {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Lang::Go => "go",
            Lang::TypeScript => "typescript",
            Lang::Rust => "rust",
            Lang::Python => "python",
        })
    }
}

impl std::str::FromStr for Lang {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "go" | "golang" => Ok(Lang::Go),
            "typescript" | "ts" => Ok(Lang::TypeScript),
            "rust" | "rs" => Ok(Lang::Rust),
            "python" | "py" => Ok(Lang::Python),
            other => Err(format!("unknown language {other:?}")),
        }
    }
}

/// One GraphQL operation document (e.g. a `.graphql` file) authored by a
/// client calling a GraphQL service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GraphQlDocument<'a> {
    /// Path relative to the consumer root, used in error messages and comments.
    pub path: &'a str,
    /// Raw `.graphql` source text containing named operations and/or fragments.
    pub source: &'a str,
}

/// One API spec in the native form the parser stores (the fields of
/// `encore_parser`'s `ir::SpecContent`, minus provenance).
#[derive(Debug, Clone, Copy)]
pub enum SpecInput<'a> {
    /// An OpenAPI 3.x document as canonical JSON text (sorted keys, compact
    /// separators, self-contained, identifier operationIds — the parser
    /// enforces all of this).
    OpenApi { json: &'a str },
    /// The endpoints a service declares with Encore's API framework, as the
    /// OpenAPI document the parser makes of them (encore_parser ADR 0022),
    /// with streams in its `x-encore-stream`.
    Encore { json: &'a str },
    /// A GraphQL SDL type-system document, the path it is mounted on
    /// (e.g. `/graphql`), and the client-authored `.graphql` operation
    /// documents compiled against it.
    GraphQl {
        sdl: &'a str,
        path: &'a str,
        documents: &'a [GraphQlDocument<'a>],
    },
    /// A compiled `google.protobuf.FileDescriptorSet` and the
    /// fully-qualified names of the exposed gRPC services.
    Grpc {
        descriptor_set: &'a [u8],
        services: &'a [String],
    },
}

impl SpecInput<'_> {
    /// The kind of spec this is.
    pub fn kind(&self) -> SpecKind {
        match self {
            SpecInput::OpenApi { .. } => SpecKind::OpenApi,
            SpecInput::Encore { .. } => SpecKind::Encore,
            SpecInput::GraphQl { .. } => SpecKind::GraphQl,
            SpecInput::Grpc { .. } => SpecKind::Grpc,
        }
    }
}

/// The kind of an API spec: as an `api` entry's `type` names it, or a
/// service's framework endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SpecKind {
    OpenApi,
    GraphQl,
    Grpc,
    Encore,
}

impl SpecKind {
    /// The name of an `api` entry of this kind that sets none, and so of its
    /// client.
    pub fn default_api_name(self) -> &'static str {
        match self {
            SpecKind::OpenApi => "openapi",
            SpecKind::GraphQl => "graphql",
            SpecKind::Grpc => "grpc",
            SpecKind::Encore => "api",
        }
    }

    /// The kind's API, as a client's doc calls it: "the catalog service's
    /// OpenAPI API".
    pub(crate) fn api(self) -> &'static str {
        match self {
            SpecKind::OpenApi => "OpenAPI API",
            SpecKind::GraphQl => "GraphQL API",
            SpecKind::Grpc => "gRPC API",
            SpecKind::Encore => "API",
        }
    }

    pub(crate) fn display_name(self) -> &'static str {
        match self {
            SpecKind::OpenApi => "OpenAPI",
            SpecKind::GraphQl => "GraphQL",
            SpecKind::Grpc => "gRPC",
            SpecKind::Encore => "API Framework",
        }
    }
}

/// The client library a generated gRPC client builds on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GrpcLibrary {
    /// Connect-RPC: `connectrpc.com/connect` (Go), `@connectrpc/connect` and
    /// `@connectrpc/connect-node` (TypeScript), `connectrpc` (Python), each
    /// speaking the gRPC protocol. Not available for Rust.
    Connect,
    /// tonic + prost. Rust only.
    Tonic,
}

impl GrpcLibrary {
    /// The default gRPC library for `lang`: Connect everywhere it exists,
    /// tonic for Rust.
    pub fn default_for(lang: Lang) -> Self {
        match lang {
            Lang::Rust => GrpcLibrary::Tonic,
            _ => GrpcLibrary::Connect,
        }
    }

    pub(crate) fn display_name(self) -> &'static str {
        match self {
            GrpcLibrary::Connect => "Connect",
            GrpcLibrary::Tonic => "tonic",
        }
    }
}

/// The client library a generated GraphQL client builds on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GraphqlLibrary {
    /// A self-contained client over the language's standard HTTP stack
    /// (net/http, fetch, reqwest, httpx); queries are generated strings.
    PlainHttp,
}

impl GraphqlLibrary {
    pub fn default_for(_lang: Lang) -> Self {
        GraphqlLibrary::PlainHttp
    }
}

/// The client library a generated OpenAPI client builds on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenApiLibrary {
    /// A self-contained client over the language's standard HTTP stack
    /// (net/http, fetch, reqwest, httpx).
    PlainHttp,
}

impl OpenApiLibrary {
    pub fn default_for(_lang: Lang) -> Self {
        OpenApiLibrary::PlainHttp
    }
}

/// Generation options. `None` fields use the per-language default.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Python, Rust, TypeScript and Go: the name of the service's `api` entry
    /// the spec is, which names its client: the module `<api_name>.py`,
    /// `<api_name>.rs` or `<api_name>.ts` of the service's package, or in Go
    /// the package `<service><api_name>`. Defaults to the name an entry of the
    /// spec's kind has when it sets none ([`SpecKind::default_api_name`]).
    pub api_name: Option<String>,
    /// The package/module name for the generated code: in Python, Rust and
    /// TypeScript the service's package, in Go the client's own; defaults to a
    /// per-language normalization of the service name (in Go, of the service
    /// and API names).
    pub package_name: Option<String>,
    pub grpc_library: Option<GrpcLibrary>,
    pub graphql_library: Option<GraphqlLibrary>,
    pub openapi_library: Option<OpenApiLibrary>,
    /// Go: the import path of the consumer's `encore_gen` directory, as its
    /// module names it (`example.com/orders/encore_gen`). A gRPC client's
    /// messages are packages under it, in its
    /// [shared](GeneratedClient::shared) files, which its own file imports;
    /// a Go gRPC client cannot be generated without it.
    pub go_gen_import_path: Option<String>,
}

/// A request to generate one client.
#[derive(Debug)]
pub struct Request<'a> {
    /// The language the client is generated in.
    pub lang: Lang,
    /// The name of the service the client calls; drives type and package
    /// naming.
    pub service_name: &'a str,
    /// The spec to generate the client from.
    pub spec: SpecInput<'a>,
    pub options: Options,
}

/// A generated client: one or more source files of its own, and the files it
/// shares with the consumer's other clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedClient {
    /// The client's own files, relative to wherever the caller places the
    /// client.
    pub files: Vec<GeneratedFile>,
    /// Files that are a consumer's once, however many of its clients use
    /// them: what is generated per `.proto` file, which the specs of several
    /// services can import (a common `money.proto`, `google/type/*`), and
    /// whose code must exist once per consumer (protobuf-go panics on a
    /// second registration of a file; the same message is one type across
    /// a consumer's clients). Paths are relative to the consumer's
    /// generated-code root (its `encore_gen`), not to the client's
    /// directory, e.g. `protos/shop/common/v1/money_pb.ts`. Two clients of
    /// one consumer that give a path must give it the same contents, and no
    /// shared file may be at the path of a client's own. A gateway client
    /// never has any.
    pub shared: Vec<GeneratedFile>,
}

/// One generated source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedFile {
    /// Path relative to wherever the caller places the client,
    /// e.g. `client.go`; a [shared](GeneratedClient::shared) file's to the
    /// consumer's generated-code root.
    pub path: String,
    pub contents: String,
}

/// Everything a backend knows about the generation request besides the spec
/// model itself.
pub(crate) struct Context<'a> {
    pub lang: Lang,
    /// The target service's name, verbatim.
    pub service_name: &'a str,
    /// The package/module name, normalized for the target language
    /// (lowercase alphanumeric for Go, snake_case for Rust/Python,
    /// camelCase for TypeScript). In Python, Rust and TypeScript, the
    /// service's package, which holds [`module_name`](Self::module_name); in
    /// Go, the client's own package, named after the service and the API.
    pub package_name: String,
    /// Python, Rust and TypeScript: the client's module in
    /// [`package_name`](Self::package_name).
    pub module_name: String,
    /// The "generated by" sentence, without comment syntax.
    pub header: String,
    /// The kind of the spec the client is of.
    pub kind: SpecKind,
    /// What runs the protoc plugins a generator needs ([`plugin::run`]).
    pub plugins: &'a dyn plugin::Plugins,
    /// Go: [`Options::go_gen_import_path`].
    pub go_gen_import_path: Option<&'a str>,
}

impl<'a> Context<'a> {
    fn new(req: &'a Request<'a>) -> Self {
        Self::with_plugins(req, &plugin::NoPlugins)
    }

    fn with_plugins(req: &'a Request<'a>, plugins: &'a dyn plugin::Plugins) -> Self {
        let api_name = req
            .options
            .api_name
            .as_deref()
            .unwrap_or_else(|| req.spec.kind().default_api_name());
        let raw = req
            .options
            .package_name
            .clone()
            .unwrap_or_else(|| match req.lang {
                // A Go package per API, named after the service and the API,
                // as Buf names one after its proto path (`catalogv1`).
                Lang::Go => format!("{}{api_name}", req.service_name),
                _ => req.service_name.to_string(),
            });
        let package_name = match req.lang {
            Lang::Go => emit::golang::package_name(&raw),
            Lang::Rust => emit::rust_ident(&emit::snake(&emit::pascal(&raw))),
            Lang::Python => emit::snake(&emit::pascal(&raw)),
            Lang::TypeScript => emit::typescript::module_name(&raw),
        };
        let module_name = match req.lang {
            Lang::Rust => emit::rust::module_name(api_name),
            Lang::TypeScript => emit::typescript::module_name(api_name),
            _ => emit::python::module_name(api_name),
        };
        Context {
            lang: req.lang,
            service_name: req.service_name,
            package_name,
            module_name,
            header: emit::generated_header(req.service_name),
            kind: req.spec.kind(),
            plugins,
            go_gen_import_path: req.options.go_gen_import_path.as_deref(),
        }
    }

    /// The path of a Go client package's file: `<package>.go`, which the
    /// caller places in a directory of the same name.
    pub(crate) fn go_path(&self) -> String {
        format!("{}.go", self.package_name)
    }

    /// The path of a TypeScript client module: `<package>/<module>.ts`.
    pub(crate) fn ts_path(&self) -> String {
        format!("{}/{}.ts", self.package_name, self.module_name)
    }

    /// The path of a Python client module: `<package>/<module>.py`.
    pub(crate) fn python_path(&self) -> String {
        format!("{}/{}.py", self.package_name, self.module_name)
    }

    /// The path of a Rust client module: `<package>/<module>.rs`.
    pub(crate) fn rust_path(&self) -> String {
        format!(
            "{}/{}.rs",
            emit::rust::file_stem(&self.package_name),
            emit::rust::file_stem(&self.module_name)
        )
    }
}

/// The `__init__.py` of the Python package that holds a service's clients:
/// one module per `(api name, kind)` of `modules`, as [`generate`] makes
/// with each [`Options::api_name`]. It imports each module on first use, so
/// using one needs only that module's libraries installed.
pub fn python_package_init(service_name: &str, modules: &[(String, SpecKind)]) -> GeneratedFile {
    let req = Request {
        lang: Lang::Python,
        service_name,
        // Only names the package; no module of its own.
        spec: SpecInput::OpenApi { json: "" },
        options: Options::default(),
    };
    let cx = Context::new(&req);
    let mut w = emit::CodeWriter::new("    ");
    emit::python::write_package_init(&mut w, &cx, modules);
    GeneratedFile {
        path: format!("{}/__init__.py", cx.package_name),
        contents: w.finish(),
    }
}

/// The `mod.rs` of the Rust module that holds a service's clients: one
/// module per `(api name, kind)` of `modules`, as [`generate`] makes with
/// each [`Options::api_name`].
pub fn rust_package_mod(service_name: &str, modules: &[(String, SpecKind)]) -> GeneratedFile {
    let req = Request {
        lang: Lang::Rust,
        service_name,
        // Only names the package; no module of its own.
        spec: SpecInput::OpenApi { json: "" },
        options: Options::default(),
    };
    let cx = Context::new(&req);
    let mut w = emit::CodeWriter::new("    ");
    emit::rust::write_package_mod(&mut w, &cx, modules);
    GeneratedFile {
        path: format!("{}/mod.rs", emit::rust::file_stem(&cx.package_name)),
        contents: w.finish(),
    }
}

/// The body of a Rust service's `src/encore_gen/mod.rs`, which the crate
/// declares with `mod encore_gen;`. It keeps the crate's lints and
/// `cargo fmt` out of the generated code. Without a header line, which the
/// file's writer adds.
pub fn rust_gen_mod() -> String {
    let mut w = emit::CodeWriter::new("    ");
    emit::rust::write_gen_mod(&mut w);
    w.finish()
}

/// The body of a Rust service's `src/encore_gen/clients/mod.rs`, given the
/// modules of the services it calls (their [`rust_package_mod`]s'
/// directories). Without a header line, which the file's writer adds.
pub fn rust_clients_mod(packages: &[&str]) -> String {
    let mut w = emit::CodeWriter::new("    ");
    emit::rust::write_clients_mod(&mut w, packages);
    w.finish()
}

/// The `index.ts` of the TypeScript module that holds a service's clients:
/// a namespace per `(api name, kind)` of `modules`, as [`generate`] makes
/// with each [`Options::api_name`].
pub fn typescript_package_index(
    service_name: &str,
    modules: &[(String, SpecKind)],
) -> GeneratedFile {
    let req = Request {
        lang: Lang::TypeScript,
        service_name,
        // Only names the package; no module of its own.
        spec: SpecInput::OpenApi { json: "" },
        options: Options::default(),
    };
    let cx = Context::new(&req);
    let mut w = emit::CodeWriter::new("  ");
    emit::typescript::write_package_index(&mut w, &cx, modules);
    GeneratedFile {
        path: format!("{}/index.ts", cx.package_name),
        contents: w.finish(),
    }
}

/// The body of a TypeScript service's `encore_gen/clients/index.ts`, given
/// the modules of the services it calls (their
/// [`typescript_package_index`]es' directories): a namespace per service.
/// Without a header line, which the file's writer adds.
pub fn typescript_clients_index(packages: &[&str]) -> String {
    let mut w = emit::CodeWriter::new("  ");
    emit::typescript::write_clients_index(&mut w, packages);
    w.finish()
}

/// The body of a Python service's `encore_gen/clients/__init__.py`, given the
/// packages of the services it calls (their [`python_package_init`]s'
/// directories): it imports each when first used, so `clients.catalog` works
/// after `from encore_gen import clients`. Without a header line, which the
/// file's writer adds.
pub fn python_clients_init(packages: &[&str]) -> String {
    let mut w = emit::CodeWriter::new("    ");
    emit::python::write_clients_init(&mut w, packages);
    w.finish()
}

/// Generates a typed client for one service's API spec, with no protoc
/// plugin to run ([`plugin::NoPlugins`]).
pub fn generate(req: &Request<'_>) -> Result<GeneratedClient, Error> {
    generate_with(req, &plugin::NoPlugins)
}

/// Generates a typed client for one service's API spec, running the protoc
/// plugins its generator needs with `plugins`.
pub fn generate_with(
    req: &Request<'_>,
    plugins: &dyn plugin::Plugins,
) -> Result<GeneratedClient, Error> {
    let cx = Context::with_plugins(req, plugins);
    let files = match req.spec {
        SpecInput::OpenApi { json } | SpecInput::Encore { json } => {
            let lib = req
                .options
                .openapi_library
                .unwrap_or_else(|| OpenApiLibrary::default_for(req.lang));
            let model = match cx.kind {
                SpecKind::Encore => {
                    let mut model = openapi::Model::parse_framework(json)?;
                    // Their clients have no streams yet.
                    if matches!(req.lang, Lang::Python | Lang::Rust) {
                        model.drop_streams();
                    }
                    model
                }
                _ => openapi::Model::parse(json)?,
            };
            openapi::backend(req.lang, lib)?.generate(&model, &cx)?
        }
        SpecInput::GraphQl {
            sdl,
            path,
            documents,
        } => {
            let lib = req
                .options
                .graphql_library
                .unwrap_or_else(|| GraphqlLibrary::default_for(req.lang));
            let model = graphql::Model::parse(sdl, path, documents)?;
            graphql::backend(req.lang, lib)?.generate(&model, &cx)?
        }
        SpecInput::Grpc {
            descriptor_set,
            services,
        } => {
            let lib = req
                .options
                .grpc_library
                .unwrap_or_else(|| GrpcLibrary::default_for(req.lang));
            let model = grpc::Model::parse(descriptor_set, services)?;
            return grpc::backend(req.lang, lib)?.generate_client(&model, &cx);
        }
    };
    Ok(GeneratedClient {
        files,
        shared: Vec::new(),
    })
}
