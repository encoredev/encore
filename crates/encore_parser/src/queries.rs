//! The salsa query graph.
//!
//! There is a single root: the [`Workspace`] you hold. It *contains* the source
//! files, so the graph starts at one node, fans out into a pipeline per file, and
//! converges into the two things you actually call — [`app_metadata`] and
//! [`diagnostics`]. Read top-to-bottom as data flow (inputs → outputs); an edit
//! travels the same edges upward and stops the moment a query backdates.
//!
//! ```text
//!   Workspace(files)            ← the one input you hold; query the outputs below on it
//!        │  (for each file)
//!        ▼
//!   SourceFile(text)            ← per-file input · the mutable ground truth
//!        │
//!      parse ──► ParsedModule   spanned AST · re-runs on every edit
//!        │
//!        ├───────────────────┐
//!        ▼                   ▼
//!   structure            positions      structure: eq ignores spans, so it
//!        │                   │           BACKDATES on whitespace/comment edits.
//!        ▼                   │           positions: NodeId → range+doc, cheap,
//!   resolved_items           │           re-runs every edit (keeps spans live).
//!        │                   │          resolved_items: resolver + discovery,
//!        └─────────┬─────────┘           span-free · BACKDATES if no summary changed.
//!                  ▼
//!            module_items ──► [Item]     join resolved_items ⨝ positions by NodeId;
//!                  │                     THE invalidation barrier (per file → per item)
//!                  │                     Go files take a package-aware detour here:
//!                  │                     go::queries::go_resolved_items(ws, file)
//!                  │                     resolves names through encore_gotypes
//!                  │                     (syntactic fallback outside any module)
//!                  ▼
//!            resource(item) ──► ResourceInfo    per resource · span-free
//!                  │
//!                  ▼
//!        app_metadata(ws) ──► AppMetadata       folds every file's resources together
//!        diagnostics(ws)  ──► [Diagnostic]      drained from the Diag accumulator
//! ```
//!
//! The split (rust-analyzer's `ItemTree`/`AstIdMap` pattern): the expensive
//! resolver + discovery lives in `resolved_items`, fed by the span-ignoring
//! `structure`, so a whitespace edit doesn't re-run it. Fresh source positions
//! come from the cheap `positions` query and are re-joined by [`crate::ir::NodeId`].
//!
//! Diagnostics aren't a normal dependency edge: they're emitted into the [`Diag`]
//! accumulator throughout the walk and validation, then drained at the root via
//! `check::accumulated::<Diag>(db, ws)` (see [`diagnostics`]).

use std::sync::Arc;

use salsa::Accumulator;
use serde::Serialize;

use crate::db::Db;
use crate::go;
use crate::ir::{
    Diagnostic, ErrorCode, Frontend, NodeId, PositionEntry, Resource, ResourceKind, Service,
    SourceRange,
};
use crate::py;
use crate::rs;
use crate::ts;

/// The role a file plays in an Encore app — which determines how it is parsed.
/// `TypeScript`/`Go` are language sources; `EncoreService` is an
/// `encore.service.json` service-definition file (JSON, not an AST). The spec
/// roles (`OpenApiSpec`/`GraphQlSchema`/`Proto`) are files referenced by a
/// service's `api` config — discovery follows those references rather than
/// classifying by extension, so a stray YAML in the repo is never ingested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileRole {
    TypeScript,
    Go,
    Rust,
    Python,
    EncoreService,
    /// An `encore.frontend.json` frontend-definition file.
    EncoreFrontend,
    /// An `encore.gateway.json` gateway-definition file.
    EncoreGateway,
    /// An `encore.domain.json` domain-definition file.
    EncoreDomain,
    /// An `encore.systest.json` file: the marker of a system test suite.
    EncoreSystest,
    /// The `encore.app.json` manifest at the app root.
    AppManifest,
    /// A Go module's `go.mod`. Ingested only for its `module` line, which is
    /// what turns a directory into an import path — and tracked as an input so
    /// that renaming a module re-analyzes what depends on it.
    GoMod,
    /// A `package.json`: which package a directory is, and how its entry
    /// points resolve. A build input for the TypeScript code under it.
    PackageJson,
    /// A `tsconfig.json` (or a `tsconfig.*.json` one extends): the `paths`
    /// and `baseUrl` TypeScript imports resolve through.
    TsConfig,
    /// A `pyproject.toml`: a Python project, whose directory (and `src/`
    /// layout) is an import root, and a build input for the code under it.
    PyProject,
    /// A `Cargo.toml`: a Cargo package (its crate roots and path
    /// dependencies), and a build input for the code under it.
    CargoToml,
    /// An OpenAPI document referenced by an `api` entry's `spec`.
    OpenApiSpec,
    /// A GraphQL SDL schema referenced by an `api` entry's `schema`.
    GraphQlSchema,
    /// A GraphQL operation document referenced by a consumer's `clients`/`gateways` config.
    GraphQlQuery,
    /// A `.proto` file under an `api` entry's `protos` dir or an app-level
    /// include root (`encore.app.json`'s `api.protos`).
    Proto,
    /// An `.env` or `.env.local`: the environment variables it sets, for the
    /// whole app at the app root, for a service at its root, and for nothing
    /// anywhere else (see [`crate::dotenv`]).
    DotEnv,
}

/// The language a source file is written in. Defined in [`crate::ir`] (the
/// error registry keys on it) and re-exported here for the salsa layer.
pub use crate::ir::Lang;

/// A file making up part of an app — the mutable ground truth. Covers both
/// language sources and `encore.service.json` config files; the [`FileRole`]
/// says which, and so which query ([`parse`] or [`service`]) will interpret it.
#[salsa::input]
pub struct SourceFile {
    #[returns(ref)]
    pub path: String,
    #[returns(ref)]
    pub text: String,
    pub role: FileRole,
    /// Stable id used to build salsa-free [`SourceRange`]s.
    pub file_id: u32,
    /// The Go semantic layer's input for this file: set on a Go file by
    /// [`crate::go_workspace::GoMirror`], so [`parse`] can share that layer's
    /// tree instead of parsing the file a second time.
    #[default]
    pub go_mirror: Option<encore_gotypes::SourceFile>,
}

/// The set of files making up an app.
#[salsa::input]
pub struct Workspace {
    #[returns(ref)]
    pub files: Vec<SourceFile>,
    /// The Go semantic layer's view of this workspace, when it holds Go
    /// files. Maintained by the same non-query code that owns `files` (see
    /// [`crate::go_workspace::GoMirror`]); `None` in workspaces built without
    /// the mirror (single-language unit tests).
    pub go: Option<encore_gotypes::GoWorkspace>,
    /// The TypeScript semantic layer's view, likewise maintained by
    /// [`crate::ts_workspace::TsMirror`]. Defaulted, so a workspace built
    /// without the mirror need not mention it.
    #[default]
    pub ts: Option<encore_tstypes::TsWorkspace>,
    /// The SQL databases' migrations directories as last listed, set by
    /// whatever owns the filesystem (see [`crate::migrations`]).
    #[default]
    #[returns(ref)]
    pub migrations: Vec<crate::migrations::MigrationDir>,
    /// The config files in the directories configs are declared in, by path,
    /// as last listed by whatever owns the filesystem (see
    /// [`crate::config_values`]).
    #[default]
    #[returns(ref)]
    pub config_files: Vec<crate::config_values::ConfigFile>,
    /// The API spec directories the services reference (proto directories,
    /// include roots), as last looked at by whatever owns the filesystem.
    /// Validation checks them on the disk; this is what has it check again
    /// when what it would find there changes, as when an empty one is
    /// deleted, which changes no file.
    #[default]
    #[returns(ref)]
    pub spec_dirs: Vec<crate::validate::SpecDirState>,
    /// Directories outside the walk whose files are in the workspace all
    /// the same, each holding a suite of its own: added by whatever owns the
    /// parse (see [`crate::ParseSession::set_overlays`]), never found in the
    /// app. A suite in one is hidden ([`crate::ir::Suite::hidden`]).
    #[default]
    #[returns(ref)]
    pub overlays: Vec<String>,
}

/// Accumulator carrying diagnostics up through the query graph.
#[salsa::accumulator]
#[derive(Debug, Clone)]
pub struct Diag(pub Diagnostic);

/// A parsed module, tagged by source language: an `Arc` around the language's
/// parse result (an AST wrapper for Go, an eagerly-reduced data bundle for the
/// others). All variants have hand-written `Update`/`PartialEq` (the standard
/// pattern for wrappers around foreign types). The `PartialEq` here is *exact*
/// (positions and comments included), so `parse` reports a change on any edit and
/// the cheap downstream `positions`/join refresh; the span-ignoring backdate lives
/// in [`StructuralModule`].
#[derive(Clone)]
pub enum ParsedModule {
    Ts(Arc<ts::ParsedTsModule>),
    Go(Arc<go::ParsedGoModule>),
    Rs(Arc<rs::ParsedRsModule>),
    Py(Arc<py::ParsedPyModule>),
}

impl PartialEq for ParsedModule {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (ParsedModule::Ts(a), ParsedModule::Ts(b)) => **a == **b,
            (ParsedModule::Go(a), ParsedModule::Go(b)) => **a == **b,
            (ParsedModule::Rs(a), ParsedModule::Rs(b)) => **a == **b,
            (ParsedModule::Py(a), ParsedModule::Py(b)) => **a == **b,
            _ => false,
        }
    }
}

// SAFETY: `maybe_update` fully overwrites `*old` with `new` and reports whether
// the value changed using `PartialEq`. Standard hand-written `Update` for a
// wrapper around a foreign type (the per-language parse bundles / the Go
// syntax tree).
unsafe impl salsa::Update for ParsedModule {
    unsafe fn maybe_update(old: *mut Self, new: Self) -> bool {
        let old = unsafe { &mut *old };
        if *old == new {
            false
        } else {
            *old = new;
            true
        }
    }
}

/// The module viewed *structurally*: identical under span (and comment) changes.
///
/// Wraps the same `Arc` as [`ParsedModule`], but its equality ignores positions —
/// each language provides an `eq_ignore_pos`. So a whitespace or comment edit
/// (which shifts offsets but changes no structure) leaves it equal, letting
/// [`structure`] backdate and the expensive [`resolved_items`] skip. A content
/// edit (a changed string, a new statement) is *not* span-only, so it compares
/// unequal and re-runs discovery.
///
/// INVARIANT / footgun: after backdating, this holds the *previous* revision's
/// AST with stale spans. Never read a range off it — positions come only from
/// [`positions`], keyed by the [`NodeId`]s that survive the backdate.
#[derive(Clone)]
pub enum StructuralModule {
    Ts(Arc<ts::ParsedTsModule>),
    Go(Arc<go::ParsedGoModule>),
    Rs(Arc<rs::ParsedRsModule>),
    Py(Arc<py::ParsedPyModule>),
}

impl PartialEq for StructuralModule {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (StructuralModule::Ts(a), StructuralModule::Ts(b)) => ts::eq_ignore_pos(a, b),
            (StructuralModule::Go(a), StructuralModule::Go(b)) => {
                go::eq_ignore_pos(&a.file, &b.file)
            }
            (StructuralModule::Rs(a), StructuralModule::Rs(b)) => rs::eq_ignore_pos(a, b),
            (StructuralModule::Py(a), StructuralModule::Py(b)) => py::eq_ignore_pos(a, b),
            _ => false,
        }
    }
}

// SAFETY: same hand-written `Update` as `ParsedModule` — overwrite and report
// change via `PartialEq` (here, the span-ignoring comparison above).
unsafe impl salsa::Update for StructuralModule {
    unsafe fn maybe_update(old: *mut Self, new: Self) -> bool {
        let old = unsafe { &mut *old };
        if *old == new {
            false
        } else {
            *old = new;
            true
        }
    }
}

impl ParsedModule {
    /// View this parsed module structurally (for the [`structure`] firewall).
    fn structural(&self) -> StructuralModule {
        match self {
            ParsedModule::Ts(m) => StructuralModule::Ts(m.clone()),
            ParsedModule::Go(m) => StructuralModule::Go(m.clone()),
            ParsedModule::Rs(m) => StructuralModule::Rs(m.clone()),
            ParsedModule::Py(m) => StructuralModule::Py(m.clone()),
        }
    }
}

/// One discovered resource as a salsa tracked struct.
///
/// Identity is `(kind, name, disambiguator)` — bare (untracked) fields, hashed
/// by salsa to correlate the item across re-runs of `module_items`. `data`/`bind_name`/`name_range`/
/// `doc` are `#[tracked]`: reading `data` records a dependency and an unchanged
/// value backdates, so a span-only edit (which changes `name_range` but not `data`)
/// doesn't re-run `resource`. `name_range` and `doc` are sourced positionally (from
/// [`positions`]); the rest come from the span-free summary.
#[salsa::tracked(debug)]
pub struct Item<'db> {
    pub kind: ResourceKind,
    #[returns(ref)]
    pub name: String,
    pub disambiguator: u32,
    #[tracked]
    #[returns(ref)]
    pub data: Resource,
    #[tracked]
    #[returns(ref)]
    pub bind_name: Option<String>,
    /// The range diagnostics about this resource's *name* point at (its name
    /// literal). Every name-level check underlines the name itself.
    #[tracked]
    pub name_range: SourceRange,
    /// The enclosing constructor expression's range (e.g. `new Bucket("b", {…})`),
    /// shown as surrounding context for a name-level diagnostic.
    #[tracked]
    pub context_range: SourceRange,
    #[tracked]
    #[returns(ref)]
    pub doc: Option<String>,
}

/// Parse a source file into the per-language module that everything else is
/// derived from. Parsing is a pure function of the text, so identical input
/// always yields an equal `ParsedModule`.
#[salsa::tracked]
pub fn parse(db: &dyn Db, file: SourceFile) -> Option<ParsedModule> {
    match file.role(db) {
        FileRole::TypeScript => {
            let (parsed, diagnostics) =
                ts::parse_module(file.file_id(db), file.text(db), file.path(db));
            for d in diagnostics {
                Diag(d).accumulate(db);
            }
            parsed.map(|p| ParsedModule::Ts(Arc::new(p)))
        }
        FileRole::Go => {
            let (parsed, diagnostics) = match file.go_mirror(db) {
                // Every edit goes through the mirror, so its text is this
                // file's and its parse is too. Should the two ever differ,
                // the file is parsed from its own text.
                Some(mirror) if **mirror.text(db) == **file.text(db) => {
                    go::parse_mirrored(db, file.file_id(db), mirror)
                }
                _ => go::parse_module(file.file_id(db), file.path(db), file.text(db)),
            };
            for d in diagnostics {
                Diag(d).accumulate(db);
            }
            parsed.map(|p| ParsedModule::Go(Arc::new(p)))
        }
        FileRole::Rust => {
            let (parsed, diagnostics) =
                rs::parse_module(file.file_id(db), file.path(db), file.text(db));
            for d in diagnostics {
                Diag(d).accumulate(db);
            }
            parsed.map(|p| ParsedModule::Rs(Arc::new(p)))
        }
        FileRole::Python => {
            let (parsed, diagnostics) =
                py::parse_module(file.file_id(db), file.path(db), file.text(db));
            for d in diagnostics {
                Diag(d).accumulate(db);
            }
            parsed.map(|p| ParsedModule::Py(Arc::new(p)))
        }
        // Config and spec files are not language modules; each is handled by
        // its own query (`service`, `frontend`, the app manifest, and the
        // spec queries).
        FileRole::EncoreService
        | FileRole::EncoreFrontend
        | FileRole::EncoreGateway
        | FileRole::EncoreDomain
        | FileRole::EncoreSystest
        | FileRole::AppManifest
        | FileRole::GoMod
        | FileRole::PackageJson
        | FileRole::TsConfig
        | FileRole::PyProject
        | FileRole::CargoToml
        | FileRole::OpenApiSpec
        | FileRole::GraphQlSchema
        | FileRole::GraphQlQuery
        | FileRole::Proto
        | FileRole::DotEnv => None,
    }
}

/// The module viewed structurally (spans ignored). The firewall input to
/// [`resolved_items`]: re-runs when `parse` changes, but backdates whenever the
/// edit was span-only, so the expensive resolver below it doesn't re-run.
#[salsa::tracked]
pub fn structure(db: &dyn Db, file: SourceFile) -> Option<StructuralModule> {
    Some(parse(db, file)?.structural())
}

/// The span-free result of the module walk: the resolver runs and discovers
/// resources + diagnostics, all addressed by [`NodeId`] rather than by span.
/// Fed by [`structure`], so a whitespace edit leaves its input — and therefore
/// this output — unchanged, and it backdates.
#[salsa::tracked(returns(ref))]
pub fn resolved_items(db: &dyn Db, file: SourceFile) -> StructuralResult {
    let Some(structure) = structure(db, file) else {
        return StructuralResult::default();
    };
    match &structure {
        StructuralModule::Ts(m) => ts::walk_result(m),
        StructuralModule::Py(m) => py::walk_result(m),
        StructuralModule::Rs(m) => rs::walk_result(m),
        StructuralModule::Go(m) => {
            let (summaries, diagnostics, named_binds) = go::walk_module(m);
            StructuralResult {
                summaries,
                diagnostics,
                named_binds,
                usage_candidates: Vec::new(),
                service_refs: Vec::new(),
                env_reads: Vec::new(),
            }
        }
    }
}

/// The span-free output of the walk, kept whole so it can backdate as a unit.
#[derive(Debug, Default, Clone, PartialEq, salsa::Update)]
pub struct StructuralResult {
    pub summaries: Vec<crate::ir::ResourceSummary>,
    pub diagnostics: Vec<crate::ir::DiagDescriptor>,
    /// The Binds that refer to an existing resource by name (`.named()`),
    /// rather than creating one.
    pub named_binds: Vec<crate::ir::NamedBind>,
    /// Every reference to a name that may be a Bind, for the frontends that
    /// resolve usages across files after the walk (see [`crate::usage`]).
    pub usage_candidates: Vec<crate::ir::UsageCandidate>,
    /// The services the file's code names (see [`crate::ir::ServiceRef`]).
    pub service_refs: Vec<crate::ir::ServiceRef>,
    /// The environment variables the file's code reads by name (see
    /// [`crate::ir::EnvRead`]), in source order.
    pub env_reads: Vec<crate::ir::EnvRead>,
}

/// Fresh source positions for every expression id, recovered from `parse`:
/// `positions[id]` is that expression's current range (and, for resource nodes,
/// its doc comment). Cheap, and re-runs on every edit to keep ranges current —
/// the counterpart to rust-analyzer's `AstIdMap`. Indexed by [`NodeId`].
#[salsa::tracked(returns(ref))]
pub fn positions(db: &dyn Db, file: SourceFile) -> Vec<PositionEntry> {
    match parse(db, file) {
        Some(ParsedModule::Ts(m)) => ts::positions(&m),
        Some(ParsedModule::Go(m)) => go::positions(&m),
        Some(ParsedModule::Rs(m)) => rs::positions(&m),
        Some(ParsedModule::Py(m)) => py::positions(&m),
        None => Vec::new(),
    }
}

/// One [`Item`] per discovered resource, joining the span-free [`resolved_items`]
/// with fresh [`positions`] by [`NodeId`]. This is the invalidation barrier:
/// span churn re-runs only `parse`/`positions`/this join (all cheap), while the
/// resolver in `resolved_items` backdates.
#[salsa::tracked(returns(ref))]
pub fn module_items<'db>(db: &'db dyn Db, ws: Workspace, file: SourceFile) -> Vec<Item<'db>> {
    // Go discovery is package-aware — a reference's meaning depends on its
    // package's scope — so it runs through its own query; the other languages
    // stay per-file.
    let result = match file.role(db) {
        FileRole::Go => crate::go::queries::go_resolved_items(db, ws, file),
        _ => resolved_items(db, file),
    };
    let positions = positions(db, file);
    let range_of = |id: NodeId| {
        positions
            .get(id.0 as usize)
            .map(|e: &PositionEntry| e.range)
    };
    // The smallest node that strictly encloses `r` — e.g. the config object
    // around an offending field. Shown as context so a field-level diagnostic
    // keeps its surroundings visible while only the field is underlined.
    let enclosing_of = |r: SourceRange| {
        positions
            .iter()
            .map(|e| e.range)
            .filter(|c| {
                c.file_id == r.file_id
                    && c.lo <= r.lo
                    && r.hi <= c.hi
                    && (c.lo < r.lo || r.hi < c.hi)
            })
            .min_by_key(|c| c.hi - c.lo)
    };

    // Resolve span-free discovery diagnostics to ranges via the fresh positions.
    for d in &result.diagnostics {
        let range = d.node_id.and_then(range_of);
        let mut diag = Diagnostic::error(d.code, d.message.clone(), range);
        if let Some(context) = range.and_then(enclosing_of) {
            diag = diag.with_context(context);
        }
        Diag(diag).accumulate(db);
    }

    let fallback = SourceRange::new(file.file_id(db), 0, 0);
    result
        .summaries
        .iter()
        .map(|s| {
            // The doc comment and the context region both hang off the
            // constructor; the diagnostic range tracks the name literal.
            let entry = positions.get(s.node_id.0 as usize);
            let doc = entry.and_then(|e| e.doc.clone());
            let context_range = entry.map(|e| e.range).unwrap_or(fallback);
            let name_range = range_of(s.name_node_id).unwrap_or(fallback);
            Item::new(
                db,
                s.kind,
                s.name.clone(),
                s.disambiguator,
                s.data.clone(),
                s.bind_name.clone(),
                name_range,
                context_range,
                doc,
            )
        })
        .collect()
}

/// The validated, span-free metadata for a single resource. Reads `data`,
/// `bind_name`, and `doc` (all `#[tracked]`) but deliberately not `item.range`,
/// so source-position shifts don't invalidate it.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct ResourceInfo {
    pub bind_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// The id of the innermost domain whose directory holds the declaring
    /// file. Computed during metadata assembly, which knows the app's
    /// domains: `None` until then, and for a resource in no domain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(skip)]
    pub(crate) payload_schema: Option<encore_lib::schemapb::Schema>,
    #[serde(flatten)]
    pub resource: Resource,
}

#[salsa::tracked]
pub fn resource<'db>(db: &'db dyn Db, item: Item<'db>) -> ResourceInfo {
    ResourceInfo {
        bind_name: item.bind_name(db).clone(),
        doc: item.doc(db).clone(),
        domain: None,
        payload_schema: None,
        resource: item.data(db).clone(),
    }
}

/// Parse a [`FileRole::EncoreService`] file's `encore.service.json` into its
/// [`Service`]. Files of any other role yield `None` (so this can be called
/// uniformly over every file, like [`module_items`]); a malformed service file
/// (bad JSON, a missing, empty or invalid name, missing or unknown `lang`) also
/// yields `None` and accumulates a diagnostic anchored at the file, or at the
/// name when the name is what is wrong.
///
/// Unlike resources, a service has no constructor expression, so there is no
/// span-free/`NodeId` split: the parsed `Service` is already span-free (just a
/// name and language), and its only source position is the whole file. Returned
/// by value (not `returns(ref)`) so it backdates on a no-op edit — a whitespace
/// change to the JSON re-parses but yields an equal `Service`, so the validation
/// and metadata queries downstream don't re-run.
#[salsa::tracked]
pub fn service(db: &dyn Db, file: SourceFile) -> Option<Service> {
    if file.role(db) != FileRole::EncoreService {
        return None;
    }
    // Pass the file path so the parsed service records its root directory (the
    // config's `run` command is relative to it); the JSON alone doesn't carry it.
    match crate::service::parse_config_at(file.text(db), file.path(db)) {
        Ok(svc) => Some(svc),
        Err(err) => {
            Diag(config_diagnostic(db, file, ErrorCode::InvalidService, err)).accumulate(db);
            None
        }
    }
}

/// The diagnostic for a config file's error: on the value it is about, with
/// the file around it for context, or on the whole file when it is about no
/// one value.
fn config_diagnostic(
    db: &dyn Db,
    file: SourceFile,
    code: ErrorCode,
    err: crate::service::ConfigError,
) -> Diagnostic {
    let whole = service_file_range(db, file);
    match err.at {
        Some((lo, hi)) => Diagnostic::error(
            code,
            err.message,
            Some(SourceRange::new(file.file_id(db), lo, hi)),
        )
        .with_context(whole),
        None => Diagnostic::error(code, err.message, Some(whole)),
    }
}

/// The whole-file [`SourceRange`] of a service file. Apart from a bad name, a
/// service config's diagnostics have no finer-grained span to point at, so
/// they anchor to the file as a whole. Shared with [`crate::validate`] for the duplicate-name note.
pub fn service_file_range(db: &dyn Db, file: SourceFile) -> SourceRange {
    SourceRange::new(file.file_id(db), 0, file.text(db).len() as u32)
}

/// Parse a [`FileRole::EncoreFrontend`] file's `encore.frontend.json` into its
/// [`Frontend`]. The frontend analogue of [`service`]: files of any other role
/// yield `None`, and a malformed config yields `None` plus a diagnostic
/// anchored at the file. Returned by value so a no-op edit backdates.
#[salsa::tracked]
pub fn frontend(db: &dyn Db, file: SourceFile) -> Option<Frontend> {
    if file.role(db) != FileRole::EncoreFrontend {
        return None;
    }
    match crate::frontend::parse_config_at(file.text(db), file.path(db)) {
        Ok(fe) => Some(fe),
        Err(err) => {
            Diag(config_diagnostic(db, file, ErrorCode::InvalidFrontend, err)).accumulate(db);
            None
        }
    }
}

/// Parse a [`FileRole::EncoreGateway`] file's `encore.gateway.json` into its
/// [`Gateway`]. The gateway analogue of [`frontend`]: files of any other role
/// yield `None`, and a malformed config yields `None` plus a diagnostic
/// anchored at the file. Returned by value so a no-op edit backdates.
#[salsa::tracked]
pub fn gateway(db: &dyn Db, file: SourceFile) -> Option<crate::ir::Gateway> {
    if file.role(db) != FileRole::EncoreGateway {
        return None;
    }
    match crate::gateway::parse_config_at(file.text(db), file.path(db)) {
        Ok(gw) => Some(gw),
        Err(err) => {
            Diag(config_diagnostic(db, file, ErrorCode::InvalidGateway, err)).accumulate(db);
            None
        }
    }
}

/// Parse a [`FileRole::EncoreDomain`] file's `encore.domain.json` into its
/// [`Domain`](crate::ir::Domain), unplaced: its id is its name. The domain
/// analogue of [`gateway`]; [`app_domains`] places it among the others.
#[salsa::tracked]
pub fn domain(db: &dyn Db, file: SourceFile) -> Option<crate::ir::Domain> {
    if file.role(db) != FileRole::EncoreDomain {
        return None;
    }
    match crate::domain::parse_config_at(file.text(db), file.path(db)) {
        Ok(d) => Some(d),
        Err(err) => {
            Diag(config_diagnostic(db, file, ErrorCode::InvalidDomain, err)).accumulate(db);
            None
        }
    }
}

/// Parse a [`FileRole::EncoreSystest`] file's `encore.systest.json` into its
/// [`Suite`](crate::ir::Suite). The suite analogue of [`frontend`], but the
/// workspace's too: a suite whose file names no language takes that of the
/// nearest project file, which is another file. Depends on the file set and
/// this file's text, so an edit elsewhere never re-runs it.
#[salsa::tracked]
pub fn suite(db: &dyn Db, ws: Workspace, file: SourceFile) -> Option<crate::ir::Suite> {
    if file.role(db) != FileRole::EncoreSystest {
        return None;
    }
    let dir = std::path::Path::new(file.path(db))
        .parent()
        .unwrap_or_else(|| std::path::Path::new(""));
    let index = file_index(db, ws);
    // In a fixed order, so the message naming several does not depend on
    // which file sorts first.
    let project_langs_of = |dir: &std::path::Path| -> Vec<crate::ir::ServiceLang> {
        [
            ("package.json", crate::ir::ServiceLang::TypeScript),
            ("go.mod", crate::ir::ServiceLang::Go),
            ("pyproject.toml", crate::ir::ServiceLang::Python),
            ("Cargo.toml", crate::ir::ServiceLang::Rust),
        ]
        .into_iter()
        .filter(|(name, _)| index.contains_key(dir.join(name).to_string_lossy().as_ref()))
        .map(|(_, lang)| lang)
        .collect()
    };
    // The nearest directory with a project file is the one the suite's code
    // is built in: a Go suite is most often a package of the app's one
    // module, whose go.mod is at the app's root.
    let project_langs = dir
        .ancestors()
        .map(project_langs_of)
        .find(|langs| !langs.is_empty())
        .unwrap_or_default();
    match crate::suite::parse_config_at(file.text(db), file.path(db), &project_langs) {
        Ok(mut suite) => {
            suite.hidden = ws
                .overlays(db)
                .iter()
                .any(|overlay| dir.starts_with(overlay));
            Some(suite)
        }
        Err(err) => {
            Diag(config_diagnostic(db, file, ErrorCode::InvalidSuite, err)).accumulate(db);
            None
        }
    }
}

/// The app's system test suites, ordered by name, with their files. A suite
/// whose name an earlier one has, in workspace order, is left out, as is one
/// whose directory is in a service's or holds one (but a hidden one, which is
/// in no service's: see [`in_encore_dir`]): [`crate::validate`] reports
/// both. Its code is then no suite's, and is held to the rules of
/// code outside every service.
#[salsa::tracked(returns(ref))]
pub fn app_suites(db: &dyn Db, ws: Workspace) -> Vec<(crate::ir::Suite, SourceFile)> {
    let services = app_services(db, ws);
    let mut suites: Vec<(crate::ir::Suite, SourceFile)> = Vec::new();
    for &file in ws.files(db) {
        let Some(suite) = suite(db, ws, file) else {
            continue;
        };
        let overlaps_service = !suite.hidden
            && services.iter().any(|svc| {
                !svc.root_dir.is_empty()
                    && !suite.root_dir.is_empty()
                    && (std::path::Path::new(&suite.root_dir).starts_with(&svc.root_dir)
                        || std::path::Path::new(&svc.root_dir).starts_with(&suite.root_dir))
            });
        if overlaps_service || suites.iter().any(|(s, _)| s.name == suite.name) {
            continue;
        }
        suites.push((suite, file));
    }
    suites.sort_by(|(a, _), (b, _)| a.name.cmp(&b.name));
    suites
}

/// The suite whose directory holds `path`, if any: the suite a file there is
/// test code of. Suites do not nest in services, so a file is a service's,
/// a suite's, or neither's. Nested suites resolve to the innermost.
pub(crate) fn owning_suite<'a>(
    suites: &'a [(crate::ir::Suite, SourceFile)],
    path: &str,
) -> Option<&'a crate::ir::Suite> {
    let p = std::path::Path::new(path);
    suites
        .iter()
        .map(|(suite, _)| suite)
        .filter(|suite| !suite.root_dir.is_empty() && p.starts_with(&suite.root_dir))
        .max_by_key(|suite| suite.root_dir.len())
}

/// The app's domains, each placed in the innermost other one whose
/// directory holds its own: its `parent`, and its `id`, the parent's id and
/// its name. Ordered by id. A domain whose id another one already has is
/// left out, as is one inside a service, which [`crate::validate`] reports;
/// with its files.
#[salsa::tracked(returns(ref))]
pub fn app_domains(db: &dyn Db, ws: Workspace) -> Vec<(crate::ir::Domain, SourceFile)> {
    let services = app_services(db, ws);
    let mut declared: Vec<(crate::ir::Domain, SourceFile)> = ws
        .files(db)
        .iter()
        .filter_map(|&file| domain(db, file).map(|d| (d, file)))
        .filter(|(d, _)| inside_service(services, &d.root_dir).is_none())
        .collect();
    // Outer domains before the ones in them, so a parent is placed first.
    declared.sort_by_key(|(d, _)| std::path::Path::new(&d.root_dir).components().count());
    let mut placed: Vec<(crate::ir::Domain, SourceFile)> = Vec::new();
    for (mut d, file) in declared {
        let parent = innermost_domain(placed.iter().map(|(d, _)| d), &d.root_dir, false)
            .map(|p| p.id.clone());
        d.id = match &parent {
            Some(parent) => format!("{parent}/{}", d.name),
            None => d.name.clone(),
        };
        d.parent = parent;
        if placed.iter().all(|(p, _)| p.id != d.id) {
            placed.push((d, file));
        }
    }
    placed.sort_by(|(a, _), (b, _)| a.id.cmp(&b.id));
    placed
}

/// The policies a file declares, read and checked, each with where it is
/// declared, and what is wrong with those that can't be read: the
/// `policies` list of an `encore.app.json` (the app's) or an
/// `encore.domain.json` (the domain's). Its problems are no diagnostics:
/// policies don't fail the parse, and [`crate::policy::policy_report`]
/// reports them. Empty for a file of any other role, and for a manifest or
/// domain file that does not parse, which is reported as such.
#[salsa::tracked(returns(ref))]
pub fn positioned_policy_declarations(db: &dyn Db, file: SourceFile) -> PolicyDeclarations {
    let text = file.text(db);
    let (policies, problems) = match file.role(db) {
        FileRole::AppManifest => {
            // The manifest is HuJSON. Standardizing blanks its comments and
            // trailing commas without moving a byte, so what is read from the
            // result is where it is written in the file.
            if encore_lib::manifest::AppManifest::parse(text).is_err() {
                return PolicyDeclarations::default();
            }
            let json = encore_lib::manifest::hujson::standardize(text);
            let Some(at) = crate::service::value_range(&json, "policies") else {
                return PolicyDeclarations::default();
            };
            encore_policy::read_policies(&json, at)
        }
        FileRole::EncoreDomain => {
            let at = domain(db, file).and_then(|_| crate::service::value_range(text, "policies"));
            let Some(at) = at else {
                return PolicyDeclarations::default();
            };
            encore_policy::read_policies(text, at)
        }
        _ => return PolicyDeclarations::default(),
    };
    let range = |at: (u32, u32)| SourceRange::new(file.file_id(db), at.0, at.1);
    PolicyDeclarations {
        policies: policies
            .into_iter()
            .map(|p| {
                let place = PolicyPlace {
                    at: range(p.at),
                    matches: p.matches_at.map(range),
                    require: range(p.require_at),
                };
                (crate::ir::Policy::from_checked(p, None), place)
            })
            .collect(),
        problems: problems
            .into_iter()
            .map(|p| (p.message, range(p.at)))
            .collect(),
    }
}

/// The policies a file declares, and what is wrong with those that can't be
/// read: see [`positioned_policy_declarations`].
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::Update)]
pub struct PolicyDeclarations {
    pub policies: Vec<(crate::ir::Policy, PolicyPlace)>,
    pub problems: Vec<(String, SourceRange)>,
}

/// Where a policy is declared: its object, and the JSON strings (quotes
/// included) of its `match` and `require`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::Update)]
pub struct PolicyPlace {
    pub at: SourceRange,
    pub matches: Option<SourceRange>,
    pub require: SourceRange,
}

/// [`positioned_policy_declarations`], without the positions: what the
/// metadata holds, which an edit that only moves a policy leaves unchanged.
#[salsa::tracked(returns(ref))]
pub fn policy_declarations(db: &dyn Db, file: SourceFile) -> Vec<crate::ir::Policy> {
    positioned_policy_declarations(db, file)
        .policies
        .iter()
        .map(|(p, _)| p.clone())
        .collect()
}

/// The files the app's policies are declared in, in the order
/// [`app_policies`] lists them, with the domain each belongs to.
pub(crate) fn policy_files(db: &dyn Db, ws: Workspace) -> Vec<(SourceFile, Option<String>)> {
    let mut files: Vec<(SourceFile, Option<String>)> = app_manifest_file(db, ws)
        .map(|f| (f, None))
        .into_iter()
        .collect();
    for (domain, file) in app_domains(db, ws) {
        files.push((*file, Some(domain.id.clone())));
    }
    files
}

/// Where each of [`app_policies`] is declared, in its order.
#[salsa::tracked(returns(ref))]
pub fn app_policy_ranges(db: &dyn Db, ws: Workspace) -> Vec<PolicyPlace> {
    policy_files(db, ws)
        .into_iter()
        .flat_map(|(file, _)| {
            positioned_policy_declarations(db, file)
                .policies
                .iter()
                .map(|(_, at)| *at)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The app's policies: its `encore.app.json`'s, then each domain's
/// `encore.domain.json`'s, in domain order.
#[salsa::tracked(returns(ref))]
pub fn app_policies(db: &dyn Db, ws: Workspace) -> Vec<crate::ir::Policy> {
    policy_files(db, ws)
        .into_iter()
        .flat_map(|(file, domain)| {
            policy_declarations(db, file)
                .iter()
                .map(|p| crate::ir::Policy {
                    domain: domain.clone(),
                    ..p.clone()
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The service whose root directory holds `dir` below it, if any: a domain
/// there would split the service, whose files are all one service's.
pub(crate) fn inside_service<'a>(services: &'a [Service], dir: &str) -> Option<&'a Service> {
    let dir = std::path::Path::new(dir);
    services.iter().find(|svc| {
        !svc.root_dir.is_empty()
            && dir != std::path::Path::new(&svc.root_dir)
            && dir.starts_with(&svc.root_dir)
    })
}

/// The innermost of `domains` whose directory holds `path`: the domain a file
/// or directory there is in. With `inclusive` false, a domain's own
/// directory is not in it, as a domain is not its own parent.
pub(crate) fn innermost_domain<'a>(
    domains: impl Iterator<Item = &'a crate::ir::Domain>,
    path: &str,
    inclusive: bool,
) -> Option<&'a crate::ir::Domain> {
    let path = std::path::Path::new(path);
    domains
        .filter(|d| {
            !d.root_dir.is_empty()
                && path.starts_with(&d.root_dir)
                && (inclusive || path != std::path::Path::new(&d.root_dir))
        })
        .max_by_key(|d| d.root_dir.len())
}

/// The workspace's files keyed by path, for resolving config references
/// (spec files, proto dirs) to their [`SourceFile`]s. Depends only on the
/// file *set* and paths, so text edits never invalidate it.
#[salsa::tracked(returns(ref))]
pub fn file_index(db: &dyn Db, ws: Workspace) -> std::collections::BTreeMap<String, SourceFile> {
    ws.files(db)
        .iter()
        .map(|f| (f.path(db).clone(), *f))
        .collect()
}

/// The workspace's files keyed by `file_id`, for mapping a semantic layer's
/// mirrored file (which keeps the workspace's id) back to the workspace's own
/// input. Like [`file_index`], it depends only on the file set.
#[salsa::tracked(returns(ref))]
pub fn files_by_id(db: &dyn Db, ws: Workspace) -> std::collections::BTreeMap<u32, SourceFile> {
    ws.files(db).iter().map(|f| (f.file_id(db), *f)).collect()
}

/// The app's `encore.app.json` file, if it has one.
pub(crate) fn app_manifest_file(db: &dyn Db, ws: Workspace) -> Option<SourceFile> {
    ws.files(db)
        .iter()
        .copied()
        .find(|f| f.role(db) == FileRole::AppManifest)
}

/// The app's parsed `encore.app.json`.
///
/// `None` both when the app has no manifest and when the one it has does not
/// parse: the manifest decides the rules the rest of the app is read under, so
/// there is no partial answer worth giving. Reporting the failure is
/// [`crate::validate::validate_app_manifest`]'s job, not this one's — a reader
/// should not have to know whether someone else already said it.
///
/// Deliberately a plain function rather than a tracked query: `AppManifest`
/// lives in `encore_lib`, which does not depend on salsa and so cannot
/// implement `Update`. The tracked queries that wrap this one memoize their own
/// answers, so the only thing repeated is the parse of one small file.
/// `crate::discover` cannot use this at all — it runs before a [`Workspace`]
/// exists — and parses the text directly.
pub(crate) fn app_manifest(
    db: &dyn Db,
    ws: Workspace,
) -> Option<encore_lib::manifest::AppManifest> {
    let file = app_manifest_file(db, ws)?;
    encore_lib::manifest::AppManifest::parse(file.text(db)).ok()
}

/// The app-level protobuf include roots from `encore.app.json`'s `api.protos`,
/// resolved against the manifest's directory and normalized. Empty when there
/// is no manifest (or no `api.protos`, or the manifest does not parse).
#[salsa::tracked(returns(ref))]
pub fn app_proto_includes(db: &dyn Db, ws: Workspace) -> Vec<String> {
    let Some(file) = app_manifest_file(db, ws) else {
        return Vec::new();
    };
    let Some(manifest) = app_manifest(db, ws) else {
        return Vec::new();
    };
    let root = std::path::Path::new(file.path(db))
        .parent()
        .unwrap_or(std::path::Path::new(""));
    manifest
        .api
        .protos
        .iter()
        .map(|p| {
            crate::discover::resolve_spec_path(root, p)
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// The byte offset a `serde_json` error points at, for anchoring a diagnostic
/// on the offending token rather than on the start of the file.
///
/// `serde_json` reports a 1-based line and column (both 0 when it has no
/// position), counting the column in bytes — which addresses the original text,
/// since HuJSON standardizing preserves offsets. Out-of-range positions clamp
/// rather than panic: a bad anchor should not cost the diagnostic.
pub(crate) fn json_error_offset(text: &str, err: &serde_json::Error) -> u32 {
    if err.line() == 0 {
        return 0;
    }
    let mut offset = 0usize;
    for (i, line) in text.split_inclusive('\n').enumerate() {
        if i + 1 == err.line() {
            let column = err.column().saturating_sub(1).min(line.len());
            return (offset + column) as u32;
        }
        offset += line.len();
    }
    text.len() as u32
}

/// Parse a [`FileRole::OpenApiSpec`] file. Diagnostics accumulate; `None`
/// means the document is unusable (extraction may still be partial on
/// operation-level problems — see [`crate::apispec::openapi`]).
#[salsa::tracked]
pub fn openapi_spec(db: &dyn Db, file: SourceFile) -> Option<crate::apispec::openapi::Output> {
    if file.role(db) != FileRole::OpenApiSpec {
        return None;
    }
    let (out, diags) =
        crate::apispec::openapi::parse(file.file_id(db), file.path(db), file.text(db));
    for d in diags {
        Diag(d).accumulate(db);
    }
    out
}

/// Parse a [`FileRole::GraphQlSchema`] file into its verbatim SDL text.
#[salsa::tracked]
pub fn graphql_schema(db: &dyn Db, file: SourceFile) -> Option<String> {
    if file.role(db) != FileRole::GraphQlSchema {
        return None;
    }
    let (out, diags) = crate::apispec::graphql::parse(file.file_id(db), file.text(db));
    for d in diags {
        Diag(d).accumulate(db);
    }
    out
}

/// The API Framework's analysis of the service `file` declares, when it has
/// an `encore` api entry: the Go analysis (ADR 0023) for a Go service, the
/// TypeScript one (ADR 0010) for a TypeScript service. The analysis reads
/// positions, so it re-runs on every edit to the service's sources; read its
/// parts through the projections below, which backdate.
fn framework_analysis(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
) -> Option<&encore_apimodel::Analysis> {
    let svc = service(db, file)?;
    if !svc
        .api
        .iter()
        .any(|e| matches!(e, crate::ir::ApiEntry::Encore(_)))
    {
        return None;
    }
    match svc.lang {
        crate::ir::ServiceLang::Go => {
            let gws = ws.go(db)?;
            let dir = crate::go_workspace::go_path(&svc.root_dir).into_owned();
            let key = encore_goapi::ServiceKey::new(db, svc.name.clone(), dir);
            Some(encore_goapi::analyze(db, gws, key))
        }
        crate::ir::ServiceLang::TypeScript => {
            let tws = ws.ts(db)?;
            // The subtree as the TypeScript workspace names its files.
            let dir = crate::ts_workspace::ts_path(&svc.root_dir);
            let key = encore_tsapi::ServiceKey::new(db, svc.name.clone(), dir);
            Some(encore_tsapi::analyze(db, tws, key))
        }
        // Config parsing refuses the entry for other languages.
        _ => None,
    }
}

/// The span-free part of [`framework_analysis`]: the service's endpoints
/// and their types.
#[salsa::tracked]
pub fn framework_api(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
) -> Option<encore_apimodel::ServiceApi> {
    framework_analysis(db, ws, file).map(|a| a.api.clone())
}

/// Where each of [`framework_api`]'s endpoints is declared, by name.
#[salsa::tracked(returns(ref))]
pub fn framework_locations(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
) -> Vec<(String, crate::ir::SourceRange)> {
    let Some(a) = framework_analysis(db, ws, file) else {
        return Vec::new();
    };
    a.api
        .endpoints
        .iter()
        .zip(&a.locations)
        .map(|(ep, loc)| {
            (
                ep.name.clone(),
                crate::ir::SourceRange::new(loc.file_id, loc.start, loc.end),
            )
        })
        .collect()
}

/// Reports what [`framework_analysis`] found wrong, as `ENC0045`. Called
/// from the validation root.
#[salsa::tracked]
pub fn framework_diagnostics(db: &dyn Db, ws: Workspace, file: SourceFile) {
    let Some(a) = framework_analysis(db, ws, file) else {
        return;
    };
    for d in &a.diagnostics {
        Diag(crate::ir::Diagnostic::error(
            crate::ir::ErrorCode::InvalidEndpoint,
            d.message.clone(),
            Some(crate::ir::SourceRange::new(
                d.location.file_id,
                d.location.start,
                d.location.end,
            )),
        ))
        .accumulate(db);
    }
}

/// A framework endpoint's entry in its service's endpoint inventory.
fn framework_endpoint(
    ep: &encore_apimodel::Endpoint,
    spec_index: u32,
    redaction: Option<crate::ir::OpenApiRedaction>,
) -> crate::ir::ExtractedEndpoint {
    crate::ir::ExtractedEndpoint {
        name: ep.name.clone(),
        doc: ep.doc.clone(),
        tags: Vec::new(),
        kv_tags: ep.tags.clone(),
        raw: ep.raw,
        stream: ep.stream.is_some(),
        spec_index,
        exposed_on: Vec::new(),
        exposed: Vec::new(),
        encoding: crate::ir::EndpointEncoding::RawHttp {
            methods: ep.methods.clone(),
            path: crate::ir::HttpPath {
                segments: ep
                    .path
                    .segments
                    .iter()
                    .map(|s| match s {
                        encore_apimodel::Segment::Literal(l) => {
                            crate::ir::PathSegment::Literal(l.clone())
                        }
                        encore_apimodel::Segment::Param(p) => {
                            crate::ir::PathSegment::Param(p.clone())
                        }
                        encore_apimodel::Segment::Wildcard(p) => {
                            crate::ir::PathSegment::Wildcard(p.clone())
                        }
                    })
                    .collect(),
            },
        },
        sensitive: ep.sensitive,
        redaction: redaction.map(crate::ir::Redaction::OpenApi),
        handler: Some(ep.handler.qualified()),
        body_limit: ep.body_limit,
    }
}

/// The parse results for a service's `api` config entries: lossless spec
/// contents plus the extracted endpoint inventory, parallel to the config's
/// entry list. `None` when the file declares no service or no APIs.
///
/// A referenced file that is missing from the workspace produces an entry
/// with no content and no endpoints — the *diagnostic* for that comes from
/// the validate step's filesystem check, which can tell "missing on disk"
/// apart from "not ingested".
///
/// Each endpoint's exposure is resolved here from the app's
/// [`gateway_routes`], which per-file extraction cannot know.
#[salsa::tracked]
pub fn service_api(db: &dyn Db, ws: Workspace, file: SourceFile) -> Option<crate::ir::ServiceApi> {
    let mut api = service_api_unexposed(db, ws, file)?;
    let routes: Vec<_> = gateway_routes(db, ws)
        .iter()
        .filter(|r| r.service == api.service)
        .map(|r| (r, crate::expose::Template::new(&r.dst)))
        .collect();
    if routes.is_empty() {
        return Some(api);
    }
    for ep in api.specs.iter_mut().flat_map(|spec| &mut spec.endpoints) {
        let claimed = ep.encoding.route();
        let templates: Vec<_> = claimed
            .router_paths()
            .into_iter()
            .map(crate::expose::Template::new)
            .collect();
        for (route, dst) in &routes {
            if !templates.iter().any(|t| dst.overlaps(t))
                || !crate::expose::methods_meet(&route.methods, &claimed.methods)
            {
                continue;
            }
            let path = templates.iter().find_map(|t| {
                if route.src == route.dst {
                    // Placed where it is, unless the route takes only part
                    // of it (`/users/me` of `/users/{id}`).
                    dst.covers(t).then(|| t.path().to_string())
                } else {
                    crate::expose::reverse(&route.src, &route.dst, t.path())
                }
            });
            if !ep.exposed.iter().any(|e| e.gateway == route.gateway) {
                ep.exposed.push(crate::ir::Exposed {
                    gateway: route.gateway.clone(),
                    path,
                });
            } else if let Some(e) = ep
                .exposed
                .iter_mut()
                .find(|e| e.gateway == route.gateway && e.path.is_none())
            {
                e.path = path;
            }
        }
        ep.exposed.sort_by(|a, b| a.gateway.cmp(&b.gateway));
        ep.exposed_on = ep.exposed.iter().map(|e| e.gateway.clone()).collect();
    }
    Some(api)
}

/// [`service_api`] with no endpoint exposed: what resolving the app's
/// expose rules reads, which `grpc` rules name methods of.
#[salsa::tracked]
pub fn service_api_unexposed(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
) -> Option<crate::ir::ServiceApi> {
    let svc = service(db, file)?;
    if svc.api.is_empty() {
        return None;
    }
    let anchor = service_file_range(db, file);
    let index = file_index(db, ws);
    let root = std::path::Path::new(&svc.root_dir);

    let empty = || crate::ir::SpecOutput {
        openapi_headers: None,
        content: None,
        endpoints: Vec::new(),
    };
    let mut specs = Vec::with_capacity(svc.api.len());
    for (i, entry) in svc.api.iter().enumerate() {
        let spec = match entry {
            crate::ir::ApiEntry::Encore(_) => match framework_api(db, ws, file) {
                Some(api) => crate::ir::SpecOutput {
                    openapi_headers: None,
                    endpoints: api
                        .endpoints
                        .iter()
                        .zip(crate::encore_api_redaction::of_api(&api))
                        .map(|(ep, redaction)| framework_endpoint(ep, i as u32, redaction))
                        .collect(),
                    content: Some(crate::ir::SpecContent::Encore(api)),
                },
                None => empty(),
            },
            crate::ir::ApiEntry::OpenApi(e) => {
                let path = crate::discover::resolve_spec_path(root, &e.spec)
                    .to_string_lossy()
                    .into_owned();
                match index.get(&path).and_then(|sf| openapi_spec(db, *sf)) {
                    Some(out) => crate::ir::SpecOutput {
                        openapi_headers: Some(out.openapi_headers),
                        content: Some(crate::ir::SpecContent::OpenApi {
                            json: out.json,
                            file: path,
                        }),
                        endpoints: with_spec_index(out.endpoints, i as u32),
                    },
                    None => empty(),
                }
            }
            // A passthrough has no document to parse, so it contributes its
            // single endpoint directly — the subtree it owns.
            crate::ir::ApiEntry::Http(e) => crate::ir::SpecOutput {
                openapi_headers: None,
                content: None,
                endpoints: vec![crate::ir::ExtractedEndpoint {
                    name: e.name.clone(),
                    doc: None,
                    tags: Vec::new(),
                    kv_tags: Default::default(),
                    raw: false,
                    stream: false,
                    spec_index: i as u32,
                    exposed_on: Vec::new(),
                    exposed: Vec::new(),
                    encoding: crate::ir::EndpointEncoding::Http {
                        prefix: e.prefix.clone(),
                        methods: e.methods.clone(),
                    },
                    sensitive: e.sensitive,
                    redaction: None,
                    handler: None,
                    body_limit: None,
                }],
            },
            crate::ir::ApiEntry::GraphQl(e) => {
                let path = crate::discover::resolve_spec_path(root, &e.schema)
                    .to_string_lossy()
                    .into_owned();
                match index.get(&path).and_then(|sf| graphql_schema(db, *sf)) {
                    Some(sdl) => crate::ir::SpecOutput {
                        openapi_headers: None,
                        content: Some(crate::ir::SpecContent::GraphQl { sdl, file: path }),
                        // The schema carries no route; the endpoint comes from
                        // the entry's mount config.
                        endpoints: vec![crate::ir::ExtractedEndpoint {
                            name: e.name.clone(),
                            doc: None,
                            tags: Vec::new(),
                            kv_tags: Default::default(),
                            raw: false,
                            stream: false,
                            spec_index: i as u32,
                            exposed_on: Vec::new(),
                            exposed: Vec::new(),
                            encoding: crate::ir::EndpointEncoding::GraphQl {
                                path: mount_path(&e.path),
                            },
                            // TODO: `@sensitive` marks in the SDL.
                            sensitive: e.sensitive,
                            redaction: None,
                            handler: None,
                            body_limit: None,
                        }],
                    },
                    None => empty(),
                }
            }
            crate::ir::ApiEntry::Grpc(e) => {
                let dir = crate::discover::resolve_spec_path(root, &e.protos);
                let entry_set = proto_source_set(db, index, &dir);
                if entry_set.files.is_empty() {
                    // Missing or empty dir: the validate step diagnoses it.
                    specs.push(empty());
                    continue;
                }
                let includes: Vec<crate::apispec::grpc::SourceSet> = app_proto_includes(db, ws)
                    .iter()
                    .map(|d| proto_source_set(db, index, std::path::Path::new(d)))
                    .collect();
                let (out, diags) = crate::apispec::grpc::compile(
                    anchor,
                    &entry_set,
                    &includes,
                    e.services.as_deref(),
                );
                for d in diags {
                    Diag(d).accumulate(db);
                }
                match out {
                    Some(out) => crate::ir::SpecOutput {
                        openapi_headers: None,
                        content: Some(crate::ir::SpecContent::Grpc {
                            descriptor_set: out.descriptor_set,
                            root_dir: dir.to_string_lossy().into_owned(),
                            services: out.services,
                        }),
                        endpoints: with_spec_index(out.endpoints, i as u32),
                    },
                    None => empty(),
                }
            }
        };
        specs.push(spec);
    }
    Some(crate::ir::ServiceApi {
        service: svc.name,
        specs,
    })
}

/// Stamps the owning config entry's position onto extracted endpoints (the
/// frontends leave it 0; only the assembly knows the entry's index).
fn with_spec_index(
    mut endpoints: Vec<crate::ir::ExtractedEndpoint>,
    index: u32,
) -> Vec<crate::ir::ExtractedEndpoint> {
    for ep in &mut endpoints {
        ep.spec_index = index;
    }
    endpoints
}

/// A GraphQL mount path (validated to start with `/`) as literal segments.
pub(crate) fn mount_path(path: &str) -> crate::ir::HttpPath {
    crate::ir::HttpPath {
        segments: path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| crate::ir::PathSegment::Literal(s.to_string()))
            .collect(),
    }
}

/// The [`FileRole::Proto`] workspace files under `dir`, as a compile source
/// set: import path = the path relative to `dir`, `/`-separated as protobuf
/// names files (see [`proto_import_path`]).
fn proto_source_set(
    db: &dyn Db,
    index: &std::collections::BTreeMap<String, SourceFile>,
    dir: &std::path::Path,
) -> crate::apispec::grpc::SourceSet {
    let origin = dir.to_string_lossy().into_owned();
    let prefix = format!("{origin}{}", std::path::MAIN_SEPARATOR);
    let files = index
        .iter()
        .filter(|(path, sf)| path.starts_with(&prefix) && sf.role(db) == FileRole::Proto)
        .map(|(path, sf)| {
            (
                proto_import_path(&path[prefix.len()..]),
                sf.text(db).clone(),
            )
        })
        .collect();
    crate::apispec::grpc::SourceSet { origin, files }
}

/// A `.proto`'s workspace path relative to its root as the file's import
/// path: `/`-separated, as imports name it and protox opens it. A Windows
/// path's `\` separators become `/`; elsewhere a `\` is part of a name, and
/// stays.
fn proto_import_path(rel: &str) -> String {
    if cfg!(windows) {
        rel.replace('\\', "/")
    } else {
        rel.to_string()
    }
}

/// The aggregated metadata for the whole app — where, eventually, TypeScript and
/// Go services and resources are merged.
#[derive(Debug, Clone, PartialEq, Serialize, salsa::Update)]
pub struct AppMetadata {
    pub services: Vec<Service>,
    pub resources: Vec<ResourceInfo>,
    /// The parsed API specs of services that declare any, in the same order
    /// as [`services`](Self::services).
    pub service_apis: Vec<crate::ir::ServiceApi>,
    /// The app's file-declared frontends (from `encore.frontend.json` files).
    /// Service-hosted frontends live on their [`Service`]'s `frontend` field;
    /// the two are merged only in the proto output.
    pub frontends: Vec<Frontend>,
    /// The app's system test suites (from `encore.systest.json` files),
    /// ordered by name. CLI/daemon-native: a suite is never deployed, so
    /// none enters the proto.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suites: Vec<crate::ir::Suite>,
    /// What each suite uses of the app, in the suites' order. It grants
    /// nothing, and stays out of the proto as the suites do.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub suite_usage: Vec<crate::ir::SuiteUsage>,
    /// The app's declared gateways: the stock ones of `encore.gateway.json`
    /// files and the ones services host (ADR 0008), in workspace order.
    /// Empty when the app declares none: then it has none.
    pub gateways: Vec<crate::ir::Gateway>,
    /// The routes of every gateway, from the app's expose rules (parser ADR
    /// 0020): by gateway, then `src`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gateway_routes: Vec<crate::ir::GatewayRoute>,
    /// The app's domains (`encore.domain.json` files), placed among each
    /// other and ordered by id. Each service's and resource's own `domain`
    /// names the one it is in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub domains: Vec<crate::ir::Domain>,
    /// The app's policies, checked: its own, then its domains'. See
    /// [`app_policies`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub policies: Vec<crate::ir::Policy>,
    /// Each service's resource usage (ADR 0004): the resources it uses and the
    /// operations it performs on each. Span-free; the positioned records are
    /// [`crate::usage::usage_records`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub usage: Vec<crate::ir::ServiceUsage>,
    /// The variables the app's `.env` files set (ADR 0012): the app root's,
    /// then each service's, each by name. Where each is set is
    /// [`crate::ir::Definitions::dotenv`].
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dotenv: Vec<crate::ir::DotEnvVar>,
}

impl AppMetadata {
    /// The app's only gateway, when it has exactly one: what a call naming
    /// no gateway is made through. An app with several has no default
    /// (parser ADR 0020), so such a call must name one.
    pub fn sole_gateway(&self) -> Option<&str> {
        match self.gateways.as_slice() {
            [only] => Some(only.name.as_str()),
            _ => None,
        }
    }

    /// The routes of the gateway named `gateway`.
    pub fn routes_of<'a>(
        &'a self,
        gateway: &'a str,
    ) -> impl Iterator<Item = &'a crate::ir::GatewayRoute> + 'a {
        self.gateway_routes
            .iter()
            .filter(move |r| r.gateway == gateway)
    }
}

/// The app metadata as an owned snapshot.
pub fn app_metadata(db: &dyn Db, ws: Workspace) -> AppMetadata {
    shared::app_metadata(db, ws).clone()
}

/// The native metadata and its protobuf form, shared across revisions.
/// Borrow the native value when converting it so a cache miss doesn't
/// copy the whole app a second time.
pub(crate) mod shared {
    use super::{AppMetadata, Arc, Db, Workspace};

    #[salsa::tracked(returns(ref))]
    pub(super) fn app_metadata(db: &dyn Db, ws: Workspace) -> AppMetadata {
        super::collect_app_metadata(db, ws)
    }

    /// Positions can move independently of the declarations and usages
    /// they describe. Track all five inputs to the conversion.
    #[salsa::tracked]
    pub(crate) fn app_proto(db: &dyn Db, ws: Workspace) -> Arc<crate::AppProto> {
        Arc::new(crate::app_metadata_to_proto(
            app_metadata(db, ws),
            crate::usage::usage_records(db, ws),
            crate::usage::service_ref_records(db, ws),
            crate::env_vars::env_var_records(db, ws),
            crate::definitions::definitions(db, ws),
        ))
    }
}

fn collect_app_metadata(db: &dyn Db, ws: Workspace) -> AppMetadata {
    // Every file flows through both queries; each no-ops for the roles it doesn't
    // handle (a `.ts` file yields no service, a service file yields no resources),
    // mirroring how Go files already pass through `module_items` producing nothing.
    let mut services = Vec::new();
    let mut service_apis = Vec::new();
    let mut frontends = Vec::new();
    for file in ws.files(db) {
        if let Some(svc) = service(db, *file) {
            services.push(svc);
            if let Some(api) = service_api(db, ws, *file) {
                service_apis.push(api);
            }
        }
        if let Some(fe) = frontend(db, *file) {
            frontends.push(fe);
        }
    }
    let mut gateways: Vec<crate::ir::Gateway> = declared_gateways(db, ws)
        .into_iter()
        .map(|(gw, _)| gw)
        .collect();
    let domains: Vec<crate::ir::Domain> =
        app_domains(db, ws).iter().map(|(d, _)| d.clone()).collect();
    // A service, frontend or gateway is in the innermost domain around its
    // root, its own directory's included. A gateway a service hosts has the
    // service's root, so the service's domain.
    let domain_of =
        |root_dir: &str| innermost_domain(domains.iter(), root_dir, true).map(|d| d.id.clone());
    for svc in &mut services {
        svc.domain = domain_of(&svc.root_dir);
    }
    let roots = ServiceRoots::new(&services);
    for fe in &mut frontends {
        fe.domain = domain_of(&fe.root_dir);
    }
    for gw in &mut gateways {
        gw.domain = domain_of(&gw.root_dir);
    }
    // Resources in a second pass: service-scoped secrets record the service
    // that declares them (by root directory), which needs the full service
    // list first.
    let mut resources = Vec::new();
    for file in ws.files(db) {
        let items = module_items(db, ws, *file);
        // The topic each subscription resolves to, by the same Bind resolution
        // that grants it `RECEIVE`: the reference's spelling is a variable, not
        // a topic. One that resolves to nothing keeps its spelling, which
        // `validate` reports.
        let topics = crate::usage::subscription_topics(db, ws, *file);
        let file_domain =
            innermost_domain(domains.iter(), file.path(db), true).map(|d| d.id.clone());
        for (i, item) in items.iter().enumerate() {
            let mut info = resource(db, *item);
            info.domain = file_domain.clone();
            match &mut info.resource {
                Resource::PubSubTopic(_) => {
                    if let Some(bind) = info.bind_name.as_deref() {
                        info.payload_schema = match file.role(db) {
                            FileRole::Go => crate::go::config::pubsub_schema(db, ws, *file, bind),
                            FileRole::TypeScript => {
                                crate::ts::config::pubsub_schema(db, ws, *file, bind)
                            }
                            FileRole::Python => {
                                crate::py::config::pubsub_schema(db, ws, *file, bind)
                            }
                            FileRole::Rust => crate::rs::config::pubsub_schema(db, ws, *file, bind),
                            _ => None,
                        };
                    }
                }
                // A database's migrations directory is configured relative to the
                // file that defines it; resolve it to an absolute path here, where
                // the path is known (the span-free walk that captured the relative
                // path is not). This stays pure — it joins strings, it does not
                // touch disk. What is in the directory is the workspace's listing.
                Resource::SqlDatabase(sql) => {
                    sql.migrations_dir = sql
                        .migrations_path
                        .as_deref()
                        .and_then(|rel| resolve_migrations_dir(file.path(db), rel));
                    let layout =
                        crate::migrations::Layout::from_source(sql.migrations_source.as_deref());
                    sql.migrations = sql
                        .migrations_dir
                        .as_deref()
                        .and_then(|dir| {
                            ws.migrations(db)
                                .iter()
                                .find(|l| l.dir == dir && Some(l.layout) == layout)
                        })
                        .and_then(|listed| listed.migrations.clone())
                        .unwrap_or_default();
                }
                // A ClickHouse database's, likewise, always in Encore's layout.
                Resource::ClickHouseDatabase(ch) => {
                    ch.migrations_dir = ch
                        .migrations_path
                        .as_deref()
                        .and_then(|rel| resolve_migrations_dir(file.path(db), rel));
                    ch.migrations = ch
                        .migrations_dir
                        .as_deref()
                        .and_then(|dir| {
                            ws.migrations(db).iter().find(|l| {
                                l.dir == dir && l.layout == crate::migrations::Layout::Encore
                            })
                        })
                        .and_then(|listed| listed.migrations.clone())
                        .unwrap_or_default();
                }
                // A service-scoped secret belongs to the service whose root
                // directory contains the defining file — the same rule, and the
                // same reason it cannot be answered during the walk. A shared
                // secret has no owner by construction. Declaring a
                // service-scoped secret outside every service leaves this
                // `None`, which [`crate::validate`] reports.
                Resource::Secret(secret) if secret.scope == crate::ir::SecretScope::Service => {
                    secret.service_name = roots.owner(file.path(db)).map(str::to_string);
                }
                // A config's schema comes from its type, which takes the
                // crate's module tree to resolve; a service-scoped one belongs
                // to its declaring service, as a secret does.
                Resource::Config(config) => {
                    if config.scope == crate::ir::ConfigScope::Service {
                        config.service_name = roots.owner(file.path(db)).map(str::to_string);
                    }
                    let schema = crate::config::config_schema(db, ws, *file, *item);
                    config.json_schema = schema.json_schema;
                    config.secret_fields = schema.secret_fields;
                }
                // A context field's schema comes from its type, as a
                // config's does. It has no owner: fields are app-wide.
                Resource::ContextField(field) => {
                    if let Some(bind) = item.bind_name(db).as_deref() {
                        field.json_schema = crate::context_fields::bind_schema(
                            db,
                            ws,
                            *file,
                            bind,
                            item.context_range(db).lo,
                        );
                    }
                }
                // A service-scoped metric belongs to its declaring service, by
                // the same rule. A group's labels are its label type's fields,
                // wherever in the crate, app or Go program that is declared;
                // one that resolves to none has none, which `validate` reports.
                Resource::Metric(metric) => {
                    if metric.scope == crate::ir::MetricScope::Service {
                        metric.service_name = roots.owner(file.path(db)).map(str::to_string);
                    }
                    if let Some(target) = &metric.label_type {
                        metric.labels = metric_labels(db, ws, *file, target).unwrap_or_default();
                    }
                }
                // A cron job's path is requested of the service that declares
                // the job. Declared outside every service it has none, which
                // [`crate::validate`] reports.
                Resource::CronJob(job) => {
                    job.service_name = roots.owner(file.path(db)).map(str::to_string);
                }
                Resource::PubSubSubscription(sub) => {
                    if let Some(Some(topic)) = topics.get(i) {
                        sub.topic = Some(topic.name.clone());
                    }
                }
                _ => {}
            }
            resources.push(info);
        }
    }
    AppMetadata {
        services,
        resources,
        service_apis,
        frontends,
        suites: app_suites(db, ws).iter().map(|(s, _)| s.clone()).collect(),
        suite_usage: crate::usage::suite_usage(db, ws).clone(),
        gateways,
        gateway_routes: gateway_routes(db, ws).clone(),
        domains,
        policies: app_policies(db, ws).clone(),
        usage: crate::usage::app_usage(db, ws).clone(),
        dotenv: crate::dotenv::dotenv_vars(db, ws).clone(),
    }
}

/// Every service the app has, ordered by name: one per `encore.service.json`.
///
/// A query, not a helper: per-file queries (`file_usages` among them) ask for
/// it, and scanning every file each time made a parse quadratic in the number
/// of files.
#[salsa::tracked(returns(ref))]
pub(crate) fn app_services(db: &dyn Db, ws: Workspace) -> Vec<Service> {
    let mut services: Vec<Service> = ws
        .files(db)
        .iter()
        .filter_map(|f| service(db, *f))
        .collect();
    services.sort_by(|a, b| a.name.cmp(&b.name));
    services
}

/// The names of the app's frontends, sorted: the `encore.frontend.json` ones
/// and those services host, which have their services' names. What a
/// frontend URL lookup in code may name.
#[salsa::tracked(returns(ref))]
pub(crate) fn app_frontend_names(db: &dyn Db, ws: Workspace) -> Vec<String> {
    let mut names: Vec<String> = ws
        .files(db)
        .iter()
        .filter_map(|&file| frontend(db, file).map(|fe| fe.name))
        .chain(
            app_services(db, ws)
                .iter()
                .filter(|svc| svc.frontend.is_some())
                .map(|svc| svc.name.clone()),
        )
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The names of the app's gateways, sorted: what a gateway URL lookup in
/// code may name.
#[salsa::tracked(returns(ref))]
pub(crate) fn app_gateway_names(db: &dyn Db, ws: Workspace) -> Vec<String> {
    let mut names: Vec<String> = declared_gateways(db, ws)
        .into_iter()
        .map(|(gw, _)| gw.name)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// The app's declared gateways, with the file each is declared in: a stock
/// gateway's `encore.gateway.json`, or the `encore.service.json` of the
/// service hosting it (ADR 0008). In workspace (path-sorted) order, so
/// "previously declared here" is deterministic.
pub(crate) fn declared_gateways(
    db: &dyn Db,
    ws: Workspace,
) -> Vec<(crate::ir::Gateway, SourceFile)> {
    let mut declared: Vec<(crate::ir::Gateway, SourceFile)> = ws
        .files(db)
        .iter()
        .filter_map(|&file| {
            gateway(db, file)
                .or_else(|| service(db, file).and_then(|svc| svc.hosted_gateway()))
                .map(|gw| (gw, file))
        })
        .collect();
    if declared.is_empty() {
        return declared;
    }
    // The frontends listing each: theirs are the origins it allows with
    // credentials, besides those its policy lists (parser ADR 0020).
    let consumers = frontend_consumers(db, ws);
    for (gw, _) in &mut declared {
        gw.frontends = consumers
            .iter()
            .filter(|(_, gateways)| gateways.contains(&gw.name))
            .map(|(name, _)| name.clone())
            .collect();
        gw.frontends.sort();
        gw.frontends.dedup();
    }
    declared
}

/// Every frontend of the app's, by name, with the gateways it lists: the
/// static frontends' and the frontend-hosting services'.
#[salsa::tracked(returns(ref))]
pub(crate) fn frontend_consumers(db: &dyn Db, ws: Workspace) -> Vec<(String, Vec<String>)> {
    let mut consumers = Vec::new();
    for &file in ws.files(db) {
        if let Some(fe) = frontend(db, file) {
            consumers.push((fe.name, fe.gateways));
        }
        if let Some(svc) = service(db, file)
            && let Some(fe) = &svc.frontend
        {
            consumers.push((svc.name.clone(), fe.gateways.clone()));
        }
    }
    consumers
}

/// One expose rule of the app's, where it is declared: in a service's
/// `api.expose` or a gateway's `expose`, or by a framework endpoint's
/// `expose=` naming its gateways.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct DeclaredRule {
    pub gateway: String,
    pub service: String,
    pub route: crate::ir::ExposeRoute,
    /// The methods it routes, uppercase and sorted; empty for every method,
    /// which only a framework endpoint's rule narrows.
    pub methods: Vec<String>,
    /// The file declaring it.
    pub file: SourceFile,
    /// The keys of the list it is in, from the file's root: what a
    /// diagnostic about it points at.
    pub keys: &'static [&'static str],
}

/// Every expose rule of the app's, in workspace order: each service's
/// `api.expose`, then each gateway's `expose`, a hosted gateway's in its
/// service's file. A Go framework endpoint's `expose=<gateways>` is a `path`
/// rule at its route on each, for its own methods: the gateway would
/// otherwise send every method at that path to the service, where another
/// endpoint may serve one privately.
pub(crate) fn declared_rules(db: &dyn Db, ws: Workspace) -> Vec<DeclaredRule> {
    let mut rules = Vec::new();
    for &file in ws.files(db) {
        if let Some(svc) = service(db, file) {
            for rule in &svc.expose {
                rules.push(DeclaredRule {
                    gateway: rule.gateway.clone(),
                    service: svc.name.clone(),
                    route: rule.route.clone(),
                    methods: Vec::new(),
                    file,
                    keys: &["api", "expose"],
                });
            }
            if let Some(api) = framework_api(db, ws, file) {
                for ep in &api.endpoints {
                    if let encore_apimodel::Expose::Gateways(names) = &ep.expose {
                        let template = framework_template(ep);
                        let methods = framework_methods(ep);
                        for gateway in names {
                            rules.push(DeclaredRule {
                                gateway: gateway.clone(),
                                service: svc.name.clone(),
                                route: crate::ir::ExposeRoute::Path(template.clone()),
                                methods: methods.clone(),
                                file,
                                keys: &[],
                            });
                        }
                    }
                }
            }
        }
    }
    for (gw, file) in declared_gateways(db, ws) {
        let keys: &'static [&'static str] = match gw.host {
            crate::ir::GatewayHost::Stock => &["expose"],
            crate::ir::GatewayHost::Service(_) => &["gateway", "expose"],
        };
        for rule in &gw.expose {
            rules.push(DeclaredRule {
                gateway: gw.name.clone(),
                service: rule.service.clone(),
                route: rule.route.clone(),
                methods: Vec::new(),
                file,
                keys,
            });
        }
    }
    rules
}

/// The methods a framework endpoint's `expose=` routes to it: its own, and
/// `HEAD` with `GET`, which Go's `ServeMux` answers with the `GET` handler.
pub(crate) fn framework_methods(ep: &encore_apimodel::Endpoint) -> Vec<String> {
    let mut methods = ep.methods.clone();
    if methods.iter().any(|m| m == "GET") && !methods.iter().any(|m| m == "HEAD") {
        methods.push("HEAD".to_string());
        methods.sort();
    }
    methods
}

/// A framework endpoint's route template.
pub(crate) fn framework_template_of(ep: &encore_apimodel::Endpoint) -> String {
    framework_template(ep)
}

fn framework_template(ep: &encore_apimodel::Endpoint) -> String {
    crate::ir::HttpPath {
        segments: ep
            .path
            .segments
            .iter()
            .map(|s| match s {
                encore_apimodel::Segment::Literal(l) => crate::ir::PathSegment::Literal(l.clone()),
                encore_apimodel::Segment::Param(p) => crate::ir::PathSegment::Param(p.clone()),
                encore_apimodel::Segment::Wildcard(p) => {
                    crate::ir::PathSegment::Wildcard(p.clone())
                }
            })
            .collect(),
    }
    .to_template()
}

/// The routes of every gateway, resolved from the app's expose rules (parser
/// ADR 0020), by gateway, then `src`: a `path` rule's path, a rewrite's `src`
/// and `dst`, and a `grpc` rule's each of the methods it names, at its own
/// path. An identical route declared twice is one.
///
/// What can't be resolved — a rule naming no service or gateway the app
/// has, a gRPC name the service's specs don't serve — is left out;
/// [`crate::validate::validate_expose`] reports it, and conflicts.
#[salsa::tracked(returns(ref))]
pub fn gateway_routes(db: &dyn Db, ws: Workspace) -> Vec<crate::ir::GatewayRoute> {
    let services = crate::clients::service_index(db, ws);
    let gateways = app_gateway_names(db, ws);
    // Rules giving one route merge their methods, `None` for every method,
    // which any rule routing every method makes it. One route whatever its
    // parameters are named, as the gateway's router and the conflict checks
    // see it, spelled as the first rule spells it.
    type Key = (String, String, String, String);
    type Merged = (String, String, Option<std::collections::BTreeSet<String>>);
    let mut routes: std::collections::BTreeMap<Key, Merged> = std::collections::BTreeMap::new();
    for rule in declared_rules(db, ws) {
        if gateways.binary_search(&rule.gateway).is_err() {
            continue;
        }
        let Some(&file) = services.get(&rule.service) else {
            continue;
        };
        let mut push = |src: String, dst: String| {
            let key = (
                rule.gateway.clone(),
                rule.service.clone(),
                crate::ir::normalize_template(&src),
                crate::ir::normalize_template(&dst),
            );
            let (_, _, methods) = routes
                .entry(key)
                .or_insert_with(|| (src, dst, Some(Default::default())));
            match methods {
                _ if rule.methods.is_empty() => *methods = None,
                Some(merged) => merged.extend(rule.methods.iter().cloned()),
                None => {}
            }
        };
        match &rule.route {
            crate::ir::ExposeRoute::Path(path) => push(path.clone(), path.clone()),
            crate::ir::ExposeRoute::Rewrite { src, dst } => push(src.clone(), dst.clone()),
            crate::ir::ExposeRoute::Grpc(names) => {
                let methods = grpc_methods(db, ws, file);
                for name in names {
                    for path in crate::expose::grpc_paths(&methods, name).unwrap_or_default() {
                        push(path.clone(), path);
                    }
                }
            }
        }
    }
    routes
        .into_iter()
        .map(
            |((gateway, service, _, _), (src, dst, methods))| crate::ir::GatewayRoute {
                gateway,
                service,
                src,
                dst,
                methods: methods.map(|m| m.into_iter().collect()).unwrap_or_default(),
            },
        )
        .collect()
}

/// The gRPC methods `file`'s service serves, each with its path: the methods
/// of the services its `grpc` specs serve, by fully-qualified name
/// (`shop.v1.ProductService.List`).
pub(crate) fn grpc_methods(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
) -> Vec<crate::expose::GrpcMethod> {
    let Some(api) = service_api_unexposed(db, ws, file) else {
        return Vec::new();
    };
    api.specs
        .iter()
        .flat_map(|spec| &spec.endpoints)
        .filter_map(|ep| match &ep.encoding {
            crate::ir::EndpointEncoding::Grpc { path, .. } => Some(crate::expose::GrpcMethod {
                name: ep.name.clone(),
                path: path.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// The services by root directory, to find the one a path is in without
/// looking at every service: [`ServiceRoots::owner`] is asked once per file,
/// and more often than that, so a scan made a parse quadratic in an app with
/// many services.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::Update)]
pub(crate) struct ServiceRoots {
    /// Keyed by path, not string, so that a root matches as
    /// [`std::path::Path::starts_with`] does: by component.
    by_root: std::collections::HashMap<std::path::PathBuf, String>,
}

impl ServiceRoots {
    /// Empty roots (a config file with no parent directory) own nothing. Of
    /// two services with one root, the later one in `services` owns it.
    pub(crate) fn new(services: &[Service]) -> Self {
        Self::of(
            services
                .iter()
                .map(|svc| (svc.root_dir.as_str(), svc.name.as_str())),
        )
    }

    /// From each service's root directory and name.
    fn of<'a>(services: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let by_root = services
            .into_iter()
            .filter(|(root, _)| !root.is_empty())
            .map(|(root, name)| (std::path::PathBuf::from(root), name.to_string()))
            .collect();
        Self { by_root }
    }

    /// The name of the service whose `root_dir` contains `path`, if any.
    /// Nested roots resolve to the most specific (longest) one.
    pub(crate) fn owner(&self, path: &str) -> Option<&str> {
        let path = std::path::Path::new(path);
        // The path's directories, innermost first: the first that is a root
        // is the longest root.
        path.ancestors()
            .filter_map(|dir| self.by_root.get_key_value(dir))
            .find(|(root, _)| !in_encore_dir(root, path))
            .map(|(_, name)| name.as_str())
    }
}

/// [`ServiceRoots`] of [`app_services`].
#[salsa::tracked(returns(ref))]
pub(crate) fn service_roots(db: &dyn Db, ws: Workspace) -> ServiceRoots {
    ServiceRoots::new(app_services(db, ws))
}

/// Whether `path` is in a `.encore` directory below `root`: one the walk
/// skips, which holds nothing of the app's but the overlays the daemon adds
/// ([`Workspace::overlays`]). A file there is in no service, whichever
/// service's directory holds it: an app whose one service is at its root
/// has its overlays there.
pub(crate) fn in_encore_dir(root: impl AsRef<std::path::Path>, path: &std::path::Path) -> bool {
    path.strip_prefix(root).is_ok_and(|rel| {
        rel.components()
            .any(|c| c.as_os_str() == crate::discover::ENCORE_DIR)
    })
}

/// Resolves a database's configured (relative) migrations directory against the
/// directory of the file that defines the database. `None` when the path does
/// not stay inside that directory — an absolute path, or one whose `..` steps
/// climb out of it — whatever language declared it: validation reports it, and
/// nothing lists or reads it.
pub(crate) fn resolve_migrations_dir(file_path: &str, migrations_path: &str) -> Option<String> {
    use std::path::{Component, Path};
    let mut depth = 0usize;
    for component in Path::new(migrations_path).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => depth = depth.checked_sub(1)?,
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(
        Path::new(file_path)
            .parent()
            .unwrap_or_else(|| Path::new(""))
            .join(migrations_path)
            .to_string_lossy()
            .into_owned(),
    )
}

/// Collect every diagnostic for the app: parse + walk errors (reachable via
/// `module_items`) plus per-resource and cross-resource validation, all rooted
/// at [`crate::validate::check`].
pub fn diagnostics(db: &dyn Db, ws: Workspace) -> Vec<Diagnostic> {
    crate::validate::check::accumulated::<Diag>(db, ws)
        .into_iter()
        .map(|d| d.0.clone())
        .collect()
}

/// The labels of the label type `target` names, seen from `file`, in its
/// language: a `#[derive(Labels)]` struct in Rust, a `TypedDict` or dataclass in Python,
/// an interface or type alias in TypeScript, a struct in Go. `None` if it
/// names none.
pub fn metric_labels(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    target: &crate::ir::SymbolRef,
) -> Option<Vec<crate::ir::MetricLabel>> {
    match file.role(db) {
        FileRole::Python => crate::py::labels::metric_labels(db, ws, file, target),
        FileRole::TypeScript => crate::ts::labels::metric_labels(db, ws, file, target).ok(),
        FileRole::Go => crate::go::labels::metric_labels(db, ws, file, target).ok(),
        _ => crate::rs::labels::metric_labels(db, ws, file, target),
    }
}

#[cfg(test)]
mod tests {
    use super::ServiceRoots;

    #[test]
    fn app_proto_tracks_positions_but_skips_unrelated_edits() {
        use super::shared::app_proto;
        use crate::testing::{assert_query_not_run, assert_query_ran};
        use crate::{Database, FileInput, build_workspace};
        use salsa::Setter;
        use std::sync::Arc;

        let mut db = Database::with_event_log();
        let source = "export const key = process.env.KEY;";
        let ws = build_workspace(&mut db, vec![FileInput::typescript("app.ts", source)]);
        let file = ws.files(&db)[0];
        let first = app_proto(&db, ws);
        db.take_events();

        file.set_text(&mut db).to(format!("{source}\nconst x = 1;"));
        let edited = app_proto(&db, ws);
        assert_query_not_run(&db, app_proto, ws, &db.take_events());
        assert!(Arc::ptr_eq(&first, &edited));

        file.set_text(&mut db).to(format!("\n{source}"));
        let moved = app_proto(&db, ws);
        assert_query_ran(&db, app_proto, ws, &db.take_events());
        assert_ne!(first, moved);
    }

    #[test]
    fn a_file_is_in_the_service_whose_root_holds_it() {
        let roots = ServiceRoots::of([("/app/users", "users"), ("/app/billing", "billing")]);
        assert_eq!(roots.owner("/app/users/api/handler.go"), Some("users"));
        assert_eq!(
            roots.owner("/app/billing/encore.service.json"),
            Some("billing")
        );
        assert_eq!(roots.owner("/app/users"), Some("users"));
        assert_eq!(roots.owner("/app/shared/util.go"), None);
    }

    #[test]
    fn a_root_matches_whole_directory_names() {
        let roots = ServiceRoots::of([("/app/users", "users")]);
        assert_eq!(roots.owner("/app/users-admin/main.go"), None);
        assert_eq!(roots.owner("/app/users/"), Some("users"));
        assert_eq!(
            ServiceRoots::of([("/app/users/", "users")]).owner("/app/users/a.ts"),
            Some("users")
        );
    }

    #[test]
    fn a_file_in_nested_roots_is_in_the_innermost_service() {
        let roots = ServiceRoots::of([("/app", "root"), ("/app/a", "a"), ("/app/a/b", "b")]);
        assert_eq!(roots.owner("/app/a/b/c/main.py"), Some("b"));
        assert_eq!(roots.owner("/app/a/main.py"), Some("a"));
        assert_eq!(roots.owner("/app/other/main.py"), Some("root"));
    }

    #[test]
    fn a_service_without_a_root_owns_nothing() {
        let roots = ServiceRoots::of([("", "rootless")]);
        assert_eq!(roots.owner("main.go"), None);
        assert_eq!(roots.owner("/app/main.go"), None);
    }

    #[test]
    fn a_file_in_an_encore_directory_is_in_no_service() {
        let roots = ServiceRoots::of([("/app", "root"), ("/app/a", "a")]);
        assert_eq!(roots.owner("/app/.encore/build/overlay.go"), None);
        assert_eq!(roots.owner("/app/a/.encore/overlay.go"), None);
        // The directory is only skipped below a root: an app in one is whole.
        let roots = ServiceRoots::of([("/home/.encore/app/svc", "svc")]);
        assert_eq!(roots.owner("/home/.encore/app/svc/main.go"), Some("svc"));
    }

    #[test]
    fn the_later_of_two_services_with_one_root_owns_it() {
        let roots = ServiceRoots::of([("/app/a", "first"), ("/app/a", "second")]);
        assert_eq!(roots.owner("/app/a/main.go"), Some("second"));
    }
}
