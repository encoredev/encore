//! Salsa-based incremental parser for Encore apps.
//!
//! This crate is the single "Encore frontend + orchestrator" layer (layer 2). It
//! sits on top of the generic, Encore-unaware syntax parsers (layer 1): `oxc`
//! for TypeScript and `encore_goparser` for Go. All salsa machinery lives here;
//! the language parsers stay pure.
//!
//! Module layout mirrors the eventual crate split so the pieces can be extracted
//! later without a rewrite:
//! - [`ir`]: plain shared types.
//! - [`ts`], [`go`], [`py`], [`rs`]: the language frontends.
//! - [`db`]/[`queries`]/[`validate`]: salsa database, queries, and validation.
//! - [`usage`]: resource usage — which service uses which resource, for which
//!   operations (ADR 0004).
//! - [`deps`]/[`watch`]: each service's import closure and the live-reload
//!   fingerprints built on it (ADR 0005).
//! - [`go_workspace`]/[`ts_workspace`]: the Go and TypeScript semantic layers'
//!   inputs, mirrored from the workspace.
//! - [`discover`]/[`render`]: the filesystem and terminal edges, shared by the
//!   `encore-parse` CLI and the daemon.
//!
//! [`testing`] holds test-only helpers for asserting incremental behaviour; it
//! is `pub` so integration tests (separate crates) can reach it.

pub mod api_document;
pub mod apispec;
pub mod clients;
pub mod config;
pub mod config_values;
pub mod context_fields;
pub mod cors_headers;
pub mod cron;
pub mod db;
pub mod definitions;
pub mod deps;
pub mod discover;
pub mod domain;
pub mod dotenv;
mod encore_api_proto;
mod encore_api_redaction;
pub mod env_vars;
pub mod expose;
pub mod frontend;
pub mod gateway;
pub mod go;
pub mod go_workspace;
pub(crate) mod graphql_queries;
pub mod ir;
pub mod migrations;
pub mod policy;
pub mod policy_sources;
pub(crate) mod process;
pub mod pubsub_schema;
pub mod py;
pub mod queries;
pub mod render;
pub mod routes;
pub mod rs;
mod schema_redaction;
pub mod secrets;
pub mod service;
pub mod services;
pub mod session;
pub(crate) mod span_index;
pub mod suite;
pub mod tags;
pub mod testing;
pub mod to_proto;
pub mod trace;
pub mod ts;
pub mod ts_entry;
pub mod ts_workspace;
pub mod usage;
pub mod validate;
pub mod watch;

pub use db::{Database, Db};
pub use queries::{AppMetadata, FileRole, Lang, ResourceInfo};
pub use session::{ParseSession, SessionOutput};
pub use to_proto::{AppProto, app_metadata_to_proto, filter_from_proto, filter_proto};
pub use watch::{Fingerprints, WatchFilter, WatchSet};

/// The meta v2 protobuf types, re-exported so consumers can work with the output
/// of [`app_metadata_to_proto`] without depending on `encore_lib` directly.
pub use encore_lib::metapb;

/// The api v1 protobuf types (endpoints, specs, the TypeSet), re-exported for
/// the same reason as [`metapb`].
pub use encore_lib::apipb;

/// The schema v2 protobuf types (type definitions and payload schemas),
/// re-exported for the same reason as [`metapb`].
pub use encore_lib::schemapb;

/// Building and resolving the path table that the metadata's `PathRef`s (e.g.
/// `ServiceDef.root_dir`) point into. Re-exported alongside [`metapb`] so
/// consumers can resolve paths out of [`app_metadata_to_proto`]'s output.
pub use encore_lib::source_index;

/// A file to feed into [`parse_app`] — a language source or an
/// `encore.service.json` service definition, distinguished by its [`FileRole`].
///
/// Produced either in memory (tests, editor buffers) or by filesystem
/// [`discover`](crate::discover); `path` is just a label for diagnostics, not a
/// path the parser reads.
#[derive(Debug, Clone)]
pub struct FileInput {
    pub path: String,
    pub text: String,
    pub role: FileRole,
}

impl FileInput {
    pub fn typescript(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::TypeScript)
    }

    pub fn go(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::Go)
    }

    pub fn rust(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::Rust)
    }

    pub fn python(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::Python)
    }

    /// An `encore.service.json` service-definition file.
    pub fn encore_service(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::EncoreService)
    }

    /// An `encore.frontend.json` frontend-definition file.
    pub fn encore_frontend(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::EncoreFrontend)
    }

    /// An `encore.gateway.json` gateway-definition file.
    pub fn encore_gateway(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::EncoreGateway)
    }

    /// An `encore.domain.json` domain-definition file.
    pub fn encore_domain(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::EncoreDomain)
    }

    /// An `encore.systest.json` suite-definition file.
    pub fn encore_systest(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::EncoreSystest)
    }

    /// The `encore.app.json` manifest.
    pub fn app_manifest(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::AppManifest)
    }

    /// An OpenAPI document referenced by a service's `api` config.
    pub fn openapi_spec(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::OpenApiSpec)
    }

    /// A GraphQL SDL schema referenced by a service's `api` config.
    pub fn graphql_schema(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::GraphQlSchema)
    }

    /// A GraphQL operation document referenced by a consumer's `clients`/`gateways` config.
    pub fn graphql_query(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::GraphQlQuery)
    }

    /// A `.proto` file under a referenced protos dir or app include root.
    pub fn proto(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::Proto)
    }

    /// An `.env` or `.env.local` file.
    pub fn dotenv(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::new(path, text, FileRole::DotEnv)
    }

    pub fn new(path: impl Into<String>, text: impl Into<String>, role: FileRole) -> Self {
        Self {
            path: path.into(),
            text: text.into(),
            role,
        }
    }
}

/// Parse an app from a set of in-memory files and return its metadata (services
/// and infrastructure resources) plus any diagnostics.
///
/// This is a convenience entry point that builds a fresh [`Database`]. For
/// incremental use (editing files between runs), drive the [`queries`] directly
/// against a long-lived `Database`.
pub fn parse_app(files: Vec<FileInput>) -> (AppMetadata, Vec<ir::Diagnostic>) {
    let mut db = Database::new();
    let ws = build_workspace(&mut db, files);
    let metadata = queries::app_metadata(&db, ws);
    let diagnostics = queries::diagnostics(&db, ws);
    (metadata, diagnostics)
}

/// An app parsed by [`parse_app_with_usage`]: its metadata with everything
/// else [`app_metadata_to_proto`] takes, and its diagnostics.
#[derive(Debug, Clone)]
pub struct ParsedApp {
    pub metadata: AppMetadata,
    /// Which service uses which resource, positioned.
    pub usage: Vec<ir::UsageRecord>,
    /// Which service names which other one, positioned.
    pub service_refs: Vec<ir::ServiceRefRecord>,
    /// Where the code reads environment variables, owned and positioned.
    pub env_vars: Vec<ir::EnvVarRecord>,
    /// Where each declaration is.
    pub definitions: ir::Definitions,
    pub diagnostics: Vec<ir::Diagnostic>,
}

impl ParsedApp {
    /// The app's metadata as the proto: [`app_metadata_to_proto`] of it all.
    pub fn to_proto(&self) -> AppProto {
        app_metadata_to_proto(
            &self.metadata,
            &self.usage,
            &self.service_refs,
            &self.env_vars,
            &self.definitions,
        )
    }
}

/// [`parse_app`], also returning what else [`app_metadata_to_proto`] takes:
/// the app's positioned usage, service-reference and environment variable
/// records, and where its declarations are.
pub fn parse_app_with_usage(files: Vec<FileInput>) -> ParsedApp {
    let mut db = Database::new();
    let ws = build_workspace(&mut db, files);
    ParsedApp {
        metadata: queries::app_metadata(&db, ws),
        usage: usage::usage_records(&db, ws).clone(),
        service_refs: usage::service_ref_records(&db, ws).clone(),
        env_vars: env_vars::env_var_records(&db, ws).clone(),
        definitions: definitions::definitions(&db, ws).clone(),
        diagnostics: queries::diagnostics(&db, ws),
    }
}

/// Build a [`queries::Workspace`] input from file inputs, assigning each a
/// stable `file_id` (its index, so a [`ir::SourceRange`] identifies a file
/// unambiguously).
///
/// Hermetic: a file's `path` is only a label, so nothing is read from the
/// filesystem, and the migrations directories its databases name are left
/// unlisted (no migrations, and not known to be missing). A caller that owns
/// the filesystem lists them with [`migrations::refresh`], as
/// [`ParseSession`] does.
pub fn build_workspace(db: &mut Database, files: Vec<FileInput>) -> queries::Workspace {
    let source_files: Vec<queries::SourceFile> = files
        .into_iter()
        .enumerate()
        .map(|(i, f)| queries::SourceFile::new(db, f.path, f.text, f.role, i as u32))
        .collect();
    // The Go semantic layer's mirror of the workspace. Hermetic: no toolchain
    // facts, so only the app's own module resolves. The session layer adds
    // the runtime modules and `go list` output — it owns the filesystem.
    let go = go_workspace::GoMirror::new(db, &source_files, Default::default());
    let ts = ts_workspace::TsMirror::new(db, &source_files);
    queries::Workspace::builder(source_files, Some(go.ws))
        .ts(Some(ts.ws))
        .new(db)
}

/// The [`FileRole`] of the file at `path` in the app (or local module) rooted
/// at `root`: [`file_role`]'s, except for Go sources and `go.mod`s in a
/// directory the Go toolchain ignores below `root` — one named `testdata` (test
/// fixtures, often whole modules of their own), or one whose name begins with
/// `.` or `_` — which are not parser input. Only the part of `path` below
/// `root` counts, so an app that is itself someone's `testdata` still parses.
pub fn app_file_role(root: &std::path::Path, path: &std::path::Path) -> Option<FileRole> {
    let role = file_role(path)?;
    if matches!(role, FileRole::Go | FileRole::GoMod) && in_go_ignored_dir(root, path) {
        return None;
    }
    if role == FileRole::TypeScript && !is_javascript_source(root, path) {
        return None;
    }
    Some(role)
}

/// Each JavaScript extension, and the TypeScript extensions `tsc` compiles to
/// it.
const COMPILED_JAVASCRIPT: &[(&str, &[&str])] = &[
    ("js", &["ts", "tsx"]),
    ("jsx", &["ts", "tsx"]),
    ("mjs", &["mts"]),
    ("cjs", &["cts"]),
];

/// The JavaScript files beside the TypeScript at `path` that `tsc` would
/// compile it to: whether each is source changes as `path` comes and goes
/// (see [`is_javascript_source`]).
pub(crate) fn compiled_javascript(path: &std::path::Path) -> Vec<std::path::PathBuf> {
    let extension = path.extension().and_then(|e| e.to_str());
    COMPILED_JAVASCRIPT
        .iter()
        .filter(|(_, sources)| extension.is_some_and(|e| sources.contains(&e)))
        .map(|(js, _)| path.with_extension(js))
        .collect()
}

/// Whether `path` is JavaScript: its role, unlike other tracked files', is
/// its name's and the files beside it.
pub(crate) fn is_javascript(path: &std::path::Path) -> bool {
    let extension = path.extension().and_then(|e| e.to_str());
    COMPILED_JAVASCRIPT
        .iter()
        .any(|(js, _)| extension == Some(*js))
}

/// Whether `path`, a TypeScript-role file, is source: any TypeScript is, and
/// JavaScript is when a `package.json` at or below `root` governs it, and it
/// is not another's output: minified, or compiled from the TypeScript beside
/// it (`tsc` with no `outDir`), which declares what it declares. JavaScript
/// no `package.json` governs, such as a Go service's static assets, is no
/// Node module.
fn is_javascript_source(root: &std::path::Path, path: &std::path::Path) -> bool {
    let extension = path.extension().and_then(|e| e.to_str());
    let Some((_, sources)) = COMPILED_JAVASCRIPT
        .iter()
        .find(|(js, _)| extension == Some(*js))
    else {
        return true;
    };
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    if stem.ends_with(".min")
        || sources
            .iter()
            .any(|source| path.with_extension(source).is_file())
    {
        return false;
    }
    path.ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(root))
        .any(|dir| dir.join("package.json").is_file())
}

/// [`app_file_role`] for `path` in an app rooted at `app_root` that is also
/// compiled from the directories `roots` outside it (its adopted local
/// modules): classified against the deepest of `roots` that contains `path`,
/// else against `app_root`. The rule by which the session admits a new file
/// and the watcher wakes for one, so the two agree on what is input.
pub(crate) fn rooted_file_role<'a>(
    app_root: &'a std::path::Path,
    roots: impl IntoIterator<Item = &'a std::path::Path>,
    path: &std::path::Path,
) -> Option<FileRole> {
    let root = roots
        .into_iter()
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.components().count())
        .unwrap_or(app_root);
    app_file_role(root, path)
}

/// Whether `path` lies in a directory below `root` that Go ignores: `testdata`,
/// or a name beginning with `.` or `_`.
fn in_go_ignored_dir(root: &std::path::Path, path: &std::path::Path) -> bool {
    path.strip_prefix(root)
        .ok()
        .and_then(std::path::Path::parent)
        .is_some_and(|dir| {
            dir.components().any(|c| {
                c.as_os_str().to_str().is_some_and(|name| {
                    name == "testdata" || name.starts_with('.') || name.starts_with('_')
                })
            })
        })
}

/// The [`FileRole`] for a path Encore parses, or `None` to skip it. The shared
/// classifier used by filesystem discovery (see [`discover`]) and by the watch
/// layer to decide which file changes are parser-relevant. Go test files
/// (`*_test.go`) are excluded, matching the old Go parser.
pub fn file_role(path: &std::path::Path) -> Option<FileRole> {
    let name = path.file_name().and_then(|n| n.to_str());
    if name == Some("encore.service.json") {
        return Some(FileRole::EncoreService);
    }
    if name == Some("encore.frontend.json") {
        return Some(FileRole::EncoreFrontend);
    }
    if name == Some("encore.gateway.json") {
        return Some(FileRole::EncoreGateway);
    }
    if name == Some("encore.domain.json") {
        return Some(FileRole::EncoreDomain);
    }
    if name == Some("encore.systest.json") {
        return Some(FileRole::EncoreSystest);
    }
    // Only the current name: an `encore.app` is an Encore v1 app's manifest,
    // which no app the v2 tooling parses has at its root (`find_app_root`
    // refuses one), so one further down is not this app's and is no input.
    if name == Some(encore_lib::manifest::AppManifest::RELATIVE_PATH) {
        return Some(FileRole::AppManifest);
    }
    if name == Some("go.mod") {
        return Some(FileRole::GoMod);
    }
    if name == Some("package.json") {
        return Some(FileRole::PackageJson);
    }
    if name.is_some_and(|n| n.starts_with("tsconfig") && n.ends_with(".json")) {
        return Some(FileRole::TsConfig);
    }
    if name == Some("pyproject.toml") {
        return Some(FileRole::PyProject);
    }
    if name == Some("Cargo.toml") {
        return Some(FileRole::CargoToml);
    }
    // Before the dotted-file rule below: these dotfiles are input.
    if name.is_some_and(|n| crate::dotenv::FILES.contains(&n)) {
        return Some(FileRole::DotEnv);
    }
    // Note: the spec roles (`OpenApiSpec`/`GraphQlSchema`/`Proto`) are never
    // produced here — a file only gets one by being *referenced* from a
    // service's `api` config (see [`discover::referenced_spec_files`]), so a
    // stray YAML/proto in the repo is never classified as parser input.
    //
    // A dotted source file is no source: Go skips it, Python can't import
    // it, and editors save through such temporaries (`.!34704!main.py`,
    // Emacs' `.#main.py`), which would otherwise report spurious changes.
    if name.is_some_and(|n| n.starts_with('.')) {
        return None;
    }
    match path.extension().and_then(|e| e.to_str()) {
        // JavaScript too: what it declares and uses is the app's as well. See
        // [`app_file_role`] for the JavaScript that is no source.
        Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs") => {
            Some(FileRole::TypeScript)
        }
        Some("go") if !name.is_some_and(|n| n.ends_with("_test.go")) => Some(FileRole::Go),
        Some("rs") => Some(FileRole::Rust),
        Some("py") => Some(FileRole::Python),
        _ => None,
    }
}
