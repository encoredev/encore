//! A long-lived incremental parse session.
//!
//! [`parse_app`](crate::parse_app) builds a throwaway [`Database`] per call;
//! that is right for one-shot parsing but discards salsa's incrementality. A
//! [`ParseSession`] instead *keeps* the database (and the [`Workspace`] /
//! [`IgnoreRules`] / [`EmbedContents`] inputs) alive across edits, so applying a
//! file change re-runs only the queries that change actually affects.
//!
//! It is the engine behind `encore run`'s live-reload: the daemon
//! [`seed`](ParseSession::seed)s a session from the app root, then feeds each
//! batch of filesystem changes through [`apply_changes`](ParseSession::apply_changes)
//! and reads the refreshed [`SessionOutput`] to decide which services to restart.
//!
//! Filesystem discovery here uses the shared `discover::app_walker`, so it
//! honors `.gitignore` and a custom `.encoreignore` (identical syntax) out of
//! the box, and the always-skipped directories
//! ([`crate::discover::is_skipped_dir`]) are pruned on top.

use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Unbounded};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use salsa::{Durability, Setter};

use crate::db::Database;
use crate::discover::{
    LocalModule, LocalModuleKind, LocalModules, app_walker, local_modules, referenced_query_files,
    referenced_spec_files,
};
use crate::ir::Diagnostic;
use crate::queries::{AppMetadata, SourceFile, Workspace, app_metadata, diagnostics};
use crate::trace;
use crate::watch::{
    EmbedContents, EmbeddedFile, Fingerprints, IgnoreFileContent, IgnoreRules, WatchFilter,
    WatchSet, is_ignore_file, service_fingerprints, watched_paths,
};
use crate::{FileInput, FileRole};

/// The outputs a [`ParseSession`] produces after a seed or a change.
#[derive(Debug, Clone)]
pub struct SessionOutput {
    /// The app's services and resources.
    pub metadata: AppMetadata,
    /// The app's positioned usage records (ADR 0004), for
    /// [`app_metadata_to_proto`](crate::app_metadata_to_proto).
    pub usage_records: Vec<crate::ir::UsageRecord>,
    /// The services each service's code names, positioned, for
    /// [`app_metadata_to_proto`](crate::app_metadata_to_proto).
    pub service_refs: Vec<crate::ir::ServiceRefRecord>,
    /// Where the app's code reads environment variables, owned and
    /// positioned, for [`app_metadata_to_proto`](crate::app_metadata_to_proto).
    pub env_vars: Vec<crate::ir::EnvVarRecord>,
    /// Where the app's declarations are, for
    /// [`app_metadata_to_proto`](crate::app_metadata_to_proto).
    pub definitions: crate::ir::Definitions,
    /// All diagnostics for the app (parse + validation).
    pub diagnostics: Vec<Diagnostic>,
    /// What the app's policies make of it: kept beside the diagnostics, as
    /// policies never fail the parse.
    pub policy: crate::ir::PolicyReport,
    /// Per-service build fingerprints; compare against the previous output's to
    /// find which services changed.
    pub fingerprints: Fingerprints,
    /// The set of files/dirs to watch.
    pub watch_set: WatchSet,
    /// The service-to-service clients each service with a `clients` list
    /// has: the surfaces of the services it lists, which the daemon
    /// generates the clients from (ADR 0019).
    pub service_clients: Vec<crate::ir::ServiceClients>,
    /// The Gateway Clients each frontend with a `gateways` declaration
    /// (file-declared or hosted by a service) has.
    pub gateway_clients: Vec<crate::ir::FrontendGatewayClients>,
    /// The clients of each system test suite: its services' and, for a
    /// TypeScript suite, its gateways'.
    pub suite_clients: Vec<crate::ir::SuiteClients>,
    /// The diagnostics about each overlay's files (see
    /// [`ParseSession::set_overlays`]), by overlay: not the app's, and not
    /// in [`diagnostics`](Self::diagnostics). An overlay with none is
    /// absent.
    pub overlay_diagnostics: BTreeMap<PathBuf, Vec<Diagnostic>>,
    /// Notes about paths that could not be read during discovery.
    pub warnings: Vec<String>,
}

impl SessionOutput {
    /// A stable content identity for the parsed app: a hash over the per-service
    /// build fingerprints. Two parses of identical source yield the same value,
    /// and any change to a service's build inputs changes it.
    ///
    /// `encore test` test mode uses this to group all test streams observing the
    /// same source into one "test run" that shares provisioned infrastructure.
    pub fn content_identity(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        // `fingerprints.entries` is sorted by service name, so this fold is
        // order-stable across parses.
        for fp in &self.fingerprints.entries {
            fp.service.hash(&mut hasher);
            fp.hash.hash(&mut hasher);
        }
        hasher.finish()
    }
}

/// What [`ParseSession::secret_declarations`] found.
#[derive(Debug, Clone, Default)]
pub struct SecretDeclarations {
    pub declarations: Vec<crate::secrets::SecretDecl>,
    /// Whether the app parsed cleanly, so the list is every declaration.
    pub complete: bool,
}

/// The raw result of walking the app's source tree.
#[derive(Default)]
struct WalkResult {
    /// path -> (role, contents) for every parseable, non-ignored file.
    files: BTreeMap<PathBuf, (FileRole, String)>,
    /// The discovered `.gitignore` / `.encoreignore` contents.
    ignores: Vec<IgnoreFileContent>,
    /// Every spec file the configs reference (whether or not it exists on
    /// disk), and the referenced directories (proto dirs, include roots).
    /// Kept so a watcher event for a path that isn't a classifiable source —
    /// a referenced spec appearing, a `.proto` added to a proto dir — is
    /// recognized as parser-relevant and triggers reconciliation.
    spec_files: BTreeSet<PathBuf>,
    spec_dirs: BTreeSet<PathBuf>,
    /// The modules outside the app it may be compiled from (see
    /// [`local_modules`]). Candidates only: the walk does not read them.
    local: LocalModules,
    warnings: Vec<String>,
}

/// See [`ParseSession::state`].
struct SessionState {
    revision: salsa::Revision,
    warnings: Vec<String>,
    dep_warnings: Vec<String>,
    extra_paths: WatchSet,
}

/// A long-lived incremental parse session over one app root.
pub struct ParseSession {
    db: Database,
    ws: Workspace,
    /// The Go semantic layer's mirror of the workspace (see
    /// [`crate::go_workspace`]). Every Go text edit flows through it too.
    go: crate::go_workspace::GoMirror,
    /// The first Go import can arrive on an edit, long after the seed.
    go_runtime_loaded: bool,
    /// The TypeScript semantic layer's mirror (see [`crate::ts_workspace`]).
    ts: crate::ts_workspace::TsMirror,
    rules: IgnoreRules,
    embeds: EmbedContents,
    /// Rebuild on file set changes, new embed contents, or a walk that
    /// can change ignore rules, referenced specs and local manifests.
    watch_base: OnceLock<WatchFilter>,
    app_root: PathBuf,
    /// Absolute path -> its salsa input, so a change updates the one file.
    files: BTreeMap<PathBuf, SourceFile>,
    /// The next `file_id` to assign. Ids are never reused, keeping
    /// [`SourceRange`](crate::ir::SourceRange)s unambiguous across edits.
    next_file_id: u32,
    /// The spec files/dirs the configs currently reference (see
    /// [`WalkResult::spec_files`]). Used to recognize watcher events for paths
    /// [`crate::file_role`] cannot classify, and to widen the watch set to
    /// referenced-but-missing files and spec directories.
    spec_files: BTreeSet<PathBuf>,
    spec_dirs: BTreeSet<PathBuf>,
    /// The app's candidate local modules (see [`WalkResult::local`]).
    local: LocalModules,
    /// The local modules the app imports, whose files are in the workspace
    /// (see [`ParseSession::adopt_local_modules`]).
    adopted: Vec<LocalModule>,
    /// The `//go:embed` directives the embedded-file set was expanded from,
    /// and the directories their matches lie under (see
    /// [`ParseSession::refresh_embeds`]).
    embed_directives: Vec<crate::go::deps::EmbedDirective>,
    embed_dirs: BTreeSet<PathBuf>,
    /// The SQL databases' migrations directories, as last listed into the
    /// workspace (see [`ParseSession::refresh_migrations`]). A change under
    /// one lists them again; nothing in them is parsed.
    migration_dirs: BTreeSet<PathBuf>,
    /// The directories configs are declared in, whose config files were last
    /// listed into the workspace (see [`ParseSession::refresh_config_files`]).
    config_dirs: BTreeSet<PathBuf>,
    warnings: Vec<String>,
    /// The external import set last checked for modules to download, so an
    /// import that cannot be had doesn't retry on every batch — only a
    /// *changed* import set (or a go.mod/go.sum edit) does.
    dep_imports: Option<BTreeSet<std::sync::Arc<str>>>,
    /// The build list as last listed: what an import's module is, and
    /// whether it has been downloaded.
    dep_listing: Option<crate::go_workspace::golist_facts::ModuleListing>,
    /// The dependency packages kept for that listing, from an earlier
    /// session or this one's seed (see [`ParseSession::keep_dep_packages`]).
    dep_kept: BTreeMap<std::sync::Arc<str>, encore_gotypes::PkgFacts>,
    /// Problems from the last listing, surfaced in the output's warnings
    /// until a retry clears them.
    dep_warnings: Vec<String>,
    /// The overlays: directories outside the walk whose files are parsed
    /// all the same (see [`ParseSession::set_overlays`]).
    overlays: BTreeSet<PathBuf>,
    /// The `go list` the seed starts for the app's Go modules, so that it
    /// runs while the seed parses rather than after. The seed's
    /// [`ParseSession::refresh_go_deps`] takes it, and is done with it
    /// whether or not it needs the list.
    dep_prefetch: Option<DepPrefetch>,
}

/// A listing of the build list started ahead of being needed, on a thread
/// of its own.
///
/// Waited for when dropped unused: a list never outlives the seed that
/// started it, since it writes the synthesized workspace and the module
/// cache, which every later list reads.
struct DepPrefetch {
    /// The modules being listed.
    modules: Vec<PathBuf>,
    handle: Option<std::thread::JoinHandle<DepListing>>,
}

impl DepPrefetch {
    /// The listing, if it is of `app_modules` (and its thread did not
    /// panic). A list of other modules is waited for and thrown away.
    fn listing_of(mut self, app_modules: &[PathBuf]) -> Option<DepListing> {
        if self.modules != app_modules {
            return None;
        }
        self.handle.take()?.join().ok()
    }
}

impl Drop for DepPrefetch {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// What listing an app's Go build list found.
struct DepListing {
    /// The modules and the standard library's root; `None` when every list
    /// failed.
    listing: Option<crate::go_workspace::golist_facts::ModuleListing>,
    /// The dependency packages an earlier session found through it (see
    /// [`kept_packages`](crate::go_workspace::golist_facts::kept_packages)).
    kept: BTreeMap<std::sync::Arc<str>, encore_gotypes::PkgFacts>,
    /// Why lists failed.
    warnings: Vec<String>,
}

/// Lists the build list of the app's Go modules: one list per group of
/// modules sharing a workspace (see
/// [`list_groups`](crate::go_workspace::golist_facts::list_groups)), the
/// first group's module winning where two name one. `fresh` lists past the
/// listings kept on disk.
fn list_go_deps(app_modules: &[PathBuf], fresh: bool) -> DepListing {
    use crate::go_workspace::golist_facts::{
        DepFactsError, ModuleListing, kept_packages, module_graphs,
    };

    let mut merged: Option<ModuleListing> = None;
    let mut warnings = Vec::new();
    for (group, listing) in module_graphs(app_modules, fresh) {
        match listing {
            Ok(found) => match &mut merged {
                None => merged = Some(found),
                Some(merged) => {
                    for module in found.modules {
                        if !merged.modules.iter().any(|m| m.path == module.path) {
                            merged.modules.push(module);
                        }
                    }
                    merged.goroot = merged.goroot.take().or(found.goroot);
                    merged.modcache = merged.modcache.take().or(found.modcache);
                }
            },
            // No Encore installation: the same silent degradation the
            // runtime-module facts already made at seed.
            Err(DepFactsError::Toolchain(_)) => {}
            Err(err) => {
                let dirs: Vec<String> = group.iter().map(|dir| dir.display().to_string()).collect();
                warnings.push(format!(
                    "resolving Go dependencies for {}: {err}",
                    dirs.join(", ")
                ));
            }
        }
    }
    let kept = match (app_modules.first(), &merged) {
        (Some(first), Some(listing)) => kept_packages(first, listing),
        _ => BTreeMap::new(),
    };
    DepListing {
        listing: merged,
        kept,
        warnings,
    }
}

/// Without the literal keyword a Go file cannot import any packages. A
/// comment or string can trigger extra work, but only parsed imports decide
/// which dependencies to resolve (see `ParseSession::refresh_go_deps`).
fn may_import_go_package(role: FileRole, text: &str) -> bool {
    role == FileRole::Go && text.contains("import")
}

/// A config value edit can reuse the app's declarations without checking
/// their dependencies in every source file. Keep the workspace, source
/// files and their Go and TypeScript mirrors at MEDIUM, their toolchains
/// at HIGH, and both config file contents and membership at LOW. Salsa
/// uses the lowest durability a query reads.
fn session_file(db: &Database, path: &Path, text: String, role: FileRole, id: u32) -> SourceFile {
    SourceFile::builder(path.to_string_lossy().into_owned(), text, role, id)
        .durability(Durability::MEDIUM)
        .new(db)
}

impl ParseSession {
    /// Seeds a session by walking `app_root` and building the salsa inputs.
    pub fn seed(app_root: PathBuf) -> Self {
        let _span = trace::span!("seed");
        let mut db = Database::new();
        let walk = {
            let _span = trace::span!("walk");
            walk_app_with_specs(&app_root, 0)
        };

        let mut files = BTreeMap::new();
        let mut next_file_id = 0u32;
        let source_files: Vec<SourceFile> = walk
            .files
            .iter()
            .map(|(path, (role, text))| {
                let sf = session_file(&db, path, text.clone(), *role, next_file_id);
                next_file_id += 1;
                files.insert(path.clone(), sf);
                sf
            })
            .collect();

        // Walking the installed Go SDK and framework can cost more than
        // parsing the whole app. Defer both until a file can import them.
        let go_runtime_loaded = walk
            .files
            .values()
            .any(|(role, text)| may_import_go_package(*role, text));
        let runtime = if go_runtime_loaded {
            crate::go_workspace::golist_facts::runtime_modules()
        } else {
            Default::default()
        };
        let go = crate::go_workspace::GoMirror::new(&mut db, &source_files, runtime);
        let ts = {
            let _span = trace::span!("ts_mirror");
            crate::ts_workspace::TsMirror::new(&db, &source_files)
        };
        let ws = Workspace::builder(source_files, Some(go.ws))
            .ts(Some(ts.ws))
            .durability(Durability::MEDIUM)
            .config_files_durability(Durability::LOW)
            .new(&db);
        let rules = IgnoreRules::new(&db, app_root.to_string_lossy().into_owned(), walk.ignores);
        // Filled from the parse's `//go:embed` directives once the session
        // exists (see `refresh_embeds`).
        let embeds = EmbedContents::new(&db, Vec::new());

        let mut session = Self {
            db,
            ws,
            go,
            go_runtime_loaded,
            ts,
            rules,
            embeds,
            watch_base: OnceLock::new(),
            app_root,
            files,
            next_file_id,
            spec_files: walk.spec_files,
            spec_dirs: walk.spec_dirs,
            local: walk.local,
            adopted: Vec::new(),
            embed_directives: Vec::new(),
            embed_dirs: BTreeSet::new(),
            migration_dirs: BTreeSet::new(),
            config_dirs: BTreeSet::new(),
            warnings: walk.warnings,
            dep_imports: None,
            dep_listing: None,
            dep_kept: BTreeMap::new(),
            dep_warnings: Vec::new(),
            dep_prefetch: None,
            overlays: BTreeSet::new(),
        };
        // Listing the build list runs `go`; start it now, so that it overlaps
        // the parse. The app's modules are known from the walk alone.
        let modules = session.go_modules();
        if go_runtime_loaded && !modules.is_empty() {
            let list = modules.clone();
            session.dep_prefetch = std::thread::Builder::new()
                .name("go-list".to_string())
                .spawn(move || list_go_deps(&list, false))
                .ok()
                .map(|handle| DepPrefetch {
                    modules,
                    handle: Some(handle),
                });
        }
        session.parse_files();
        session.adopt_local_modules();
        session.refresh_go_deps(false);
        session.find_dep_packages();
        session.refresh_embeds(true);
        session.refresh_migrations(true);
        session.refresh_config_files(&[], true);
        session.refresh_spec_dirs();
        session
    }

    /// The session's source files: those a language frontend reads.
    fn source_files(&self) -> Vec<SourceFile> {
        self.files
            .values()
            .copied()
            .filter(|file| {
                matches!(
                    file.role(&self.db),
                    FileRole::TypeScript | FileRole::Go | FileRole::Rust | FileRole::Python
                )
            })
            .collect()
    }

    /// Parses the session's source files concurrently, then precomputes
    /// imports for TypeScript and Python. Go needs the dependency facts
    /// listed later. Rust dependencies are package-wide, so leave them to
    /// the service walk, which expands each package just once.
    fn parse_files(&self) {
        let _span = trace::span!("parse_files");
        let mut files = self.source_files();
        self.for_each_concurrently(&files, |db, &file| {
            let _ = crate::queries::parse(db, file);
        });
        files.retain(|file| matches!(file.role(&self.db), FileRole::TypeScript | FileRole::Python));
        let ws = self.ws;
        self.for_each_concurrently(&files, |db, &file| {
            let _ = crate::deps::direct_deps(db, ws, file);
        });
    }

    /// Finds the packages of the app's Go imports outside it concurrently:
    /// each is its directory listed and its files' clauses read, as its
    /// module puts it (see `encore_gotypes::dep_package`), which the
    /// resolution after would otherwise do one at a time.
    fn find_dep_packages(&mut self) {
        let _span = trace::span!("find_dep_packages");
        let imports: Vec<std::sync::Arc<str>> =
            encore_gotypes::external_import_paths(&self.db, self.go.ws)
                .iter()
                .cloned()
                .collect();
        let ws = self.go.ws;
        self.for_each_concurrently(&imports, |db, import| {
            let _ = encore_gotypes::package_name(db, ws, import.clone());
        });
        self.keep_dep_packages(&imports);
    }

    /// Keeps the dependency packages found through the build list for the
    /// next session, which then knows them rather than finding them again:
    /// the packages of `imports`, and of what the packages they need import,
    /// as the directories listed for them tell (see
    /// [`GoMirror::take_listed_dirs`](crate::go_workspace::GoMirror::take_listed_dirs)).
    /// Those not kept already, in directories whose files never change (see
    /// [`unchanging`](crate::go_workspace::golist_facts::unchanging)).
    fn keep_dep_packages(&mut self, imports: &[std::sync::Arc<str>]) {
        use crate::go_workspace::golist_facts::{
            import_path_of, in_runtime_module, keep_packages, unchanging,
        };

        let _span = trace::span!("keep_dep_packages");
        let (Some(listing), Some(first)) = (&self.dep_listing, self.go_modules().first().cloned())
        else {
            return;
        };
        let mut candidates: BTreeSet<std::sync::Arc<str>> = imports.iter().cloned().collect();
        candidates.extend(
            self.go
                .take_listed_dirs()
                .iter()
                .filter_map(|dir| import_path_of(listing, dir))
                .map(std::sync::Arc::from),
        );
        let mut found = Vec::new();
        for import in &candidates {
            if self.dep_kept.contains_key(import) || in_runtime_module(import) {
                continue;
            }
            let Some(pkg) = encore_gotypes::dep_package(&self.db, self.go.ws, import.clone())
            else {
                continue;
            };
            let dir = pkg.dir(&self.db);
            if !unchanging(listing, dir) {
                continue;
            }
            let files = pkg
                .files(&self.db)
                .iter()
                .filter_map(|f| match f.origin(&self.db) {
                    encore_gotypes::FileOrigin::Dep { path, .. } => path
                        .strip_prefix(&**dir)
                        .and_then(|name| name.strip_prefix('/'))
                        .map(std::sync::Arc::from),
                    encore_gotypes::FileOrigin::App(_) => None,
                })
                .collect();
            let facts = encore_gotypes::PkgFacts {
                name: pkg.name(&self.db).clone(),
                dir: dir.clone(),
                go_files: files,
                test_go_files: Vec::new(),
                x_test_go_files: Vec::new(),
            };
            found.push((import.clone(), facts));
        }
        if found.is_empty() {
            return;
        }
        self.dep_kept.extend(found);
        keep_packages(&first, listing, &self.dep_kept);
    }

    /// Runs `query` for each of `items`, on as many threads as there are
    /// cores. Each thread queries through a handle of its own on the one
    /// database, which keeps what every one computes, for whatever reads it
    /// after; a query waits on another thread's computing what it needs.
    /// The threads are done before this returns, as they must be before
    /// anything changes an input.
    fn for_each_concurrently<T: Sync>(&self, items: &[T], query: impl Fn(&Database, &T) + Sync) {
        // A thread is worth starting for a few dozen files.
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(items.len() / 32);
        if threads <= 1 {
            return;
        }
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                let db = self.db.clone();
                let (query, next) = (&query, &next);
                scope.spawn(move || {
                    while let Some(item) =
                        items.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                    {
                        query(&db, item);
                    }
                });
            }
        });
    }

    /// The app root this session is rooted at.
    pub fn app_root(&self) -> &Path {
        &self.app_root
    }

    /// Whether the app has no parseable source files at all.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// The directories of the app's own Go modules: those under the app root,
    /// not the local roots its imports reach.
    pub fn go_modules(&self) -> Vec<PathBuf> {
        // The semantic layer names a module's directory in its own spelling
        // (see `go_workspace::go_path`); this is the workspace's.
        let dirs: BTreeMap<String, &Path> = self
            .files
            .iter()
            .filter(|(_, sf)| sf.role(&self.db) == FileRole::GoMod)
            .filter_map(|(path, sf)| {
                Some((
                    crate::go_workspace::module_dir(sf.path(&self.db)),
                    path.parent()?,
                ))
            })
            .collect();
        self.go
            .ws
            .modules(&self.db)
            .iter()
            .filter_map(|m| dirs.get(&*m.dir))
            .filter(|dir| dir.starts_with(&self.app_root))
            .map(|dir| dir.to_path_buf())
            .collect()
    }

    /// The current source files indexed by their `file_id`, for diagnostic
    /// rendering (the renderer indexes `files[file_id]`; see
    /// [`crate::render::DiagnosticRenderer::render`]). Slots left by removed
    /// files are empty placeholders — live diagnostics never index them.
    pub fn files_by_id(&self) -> Vec<FileInput> {
        let mut files = self.empty_file_slots();
        for &sf in self.files.values() {
            files[sf.file_id(&self.db) as usize] = self.file_input(sf);
        }
        files
    }

    /// The files needed to render this session's output, indexed like
    /// [`Self::files_by_id`]. Leave unrelated slots empty so a single
    /// diagnostic doesn't copy the entire app's source into the snapshot.
    pub fn diagnostic_files(&self, output: &SessionOutput) -> Vec<FileInput> {
        let diagnostics = output
            .diagnostics
            .iter()
            .chain(output.overlay_diagnostics.values().flatten());
        self.render_files(diagnostics, &output.policy)
    }

    /// The files needed to render a policy check alone.
    pub fn policy_files(&self, report: &crate::ir::PolicyReport) -> Vec<FileInput> {
        self.render_files(std::iter::empty(), report)
    }

    fn render_files<'a>(
        &self,
        diagnostics: impl Iterator<Item = &'a Diagnostic>,
        report: &crate::ir::PolicyReport,
    ) -> Vec<FileInput> {
        let mut diagnostics = diagnostics.peekable();
        if diagnostics.peek().is_none() && report.findings.is_empty() {
            return Vec::new();
        }

        let mut files = self.empty_file_slots();
        let by_id = crate::queries::files_by_id(&self.db, self.ws);
        let mut include = |range: Option<crate::ir::SourceRange>| {
            let Some(range) = range else { return };
            let Some(&sf) = by_id.get(&range.file_id) else {
                return;
            };
            let slot = &mut files[range.file_id as usize];
            if slot.path.is_empty() {
                *slot = self.file_input(sf);
            }
        };
        for d in diagnostics {
            include(d.range);
            for note in &d.related {
                include(note.range);
            }
        }
        for finding in &report.findings {
            include(finding.range);
            include(finding.policy_range);
            for note in &finding.related {
                include(note.range);
            }
        }
        files
    }

    fn empty_file_slots(&self) -> Vec<FileInput> {
        vec![
            FileInput::new(String::new(), String::new(), FileRole::TypeScript);
            self.next_file_id as usize
        ]
    }

    fn file_input(&self, sf: SourceFile) -> FileInput {
        FileInput::new(
            sf.path(&self.db).clone(),
            sf.text(&self.db).clone(),
            sf.role(&self.db),
        )
    }

    /// The current metadata and source positions, shared so published
    /// revisions can retain them across edits.
    pub fn shared_app_proto(&self) -> Arc<crate::AppProto> {
        crate::queries::shared::app_proto(&self.db, self.ws)
    }

    /// Reads the current outputs (querying the salsa graph; unchanged queries
    /// return cached results).
    pub fn output(&self) -> SessionOutput {
        let _span = trace::span!("output");
        let mut warnings = self.warnings.clone();
        warnings.extend(self.dep_warnings.iter().cloned());
        // One span per output, so a profile shows which one pulls in the
        // expensive queries (the first to need a query pays for it).
        macro_rules! timed {
            ($name:literal, $e:expr) => {{
                let _span = trace::span!($name);
                $e
            }};
        }
        let (diagnostics, overlay_diagnostics) =
            self.split_diagnostics(timed!("diagnostics", diagnostics(&self.db, self.ws)));
        SessionOutput {
            metadata: timed!("app_metadata", app_metadata(&self.db, self.ws)),
            usage_records: timed!(
                "usage_records",
                crate::usage::usage_records(&self.db, self.ws).clone()
            ),
            service_refs: timed!(
                "service_refs",
                crate::usage::service_ref_records(&self.db, self.ws).clone()
            ),
            env_vars: timed!(
                "env_vars",
                crate::env_vars::env_var_records(&self.db, self.ws).clone()
            ),
            definitions: timed!(
                "definitions",
                crate::definitions::definitions(&self.db, self.ws).clone()
            ),
            diagnostics,
            policy: timed!(
                "policy",
                crate::policy::policy_report(&self.db, self.ws).clone()
            ),
            fingerprints: timed!(
                "fingerprints",
                service_fingerprints(&self.db, self.ws, self.embeds)
            ),
            watch_set: timed!("watch_set", self.widened_watch_set()),
            service_clients: timed!(
                "service_clients",
                crate::clients::service_clients(&self.db, self.ws)
            ),
            gateway_clients: timed!(
                "gateway_clients",
                crate::clients::gateway_clients(&self.db, self.ws)
            ),
            suite_clients: timed!(
                "suite_clients",
                crate::clients::suite_clients(&self.db, self.ws)
            ),
            overlay_diagnostics,
            warnings,
        }
    }

    /// `diagnostics` parted into the app's and each overlay's: one is an
    /// overlay's when it points into a file of the overlay.
    fn split_diagnostics(
        &self,
        diagnostics: Vec<Diagnostic>,
    ) -> (Vec<Diagnostic>, BTreeMap<PathBuf, Vec<Diagnostic>>) {
        let mut overlays: BTreeMap<PathBuf, Vec<Diagnostic>> = BTreeMap::new();
        if self.overlays.is_empty() {
            return (diagnostics, overlays);
        }
        let overlay_of: BTreeMap<u32, &PathBuf> = self
            .files
            .iter()
            .filter_map(|(path, file)| {
                let overlay = self.overlays.iter().find(|o| path.starts_with(o))?;
                Some((file.file_id(&self.db), overlay))
            })
            .collect();
        let mut app = Vec::new();
        for diagnostic in diagnostics {
            match diagnostic
                .range
                .and_then(|range| overlay_of.get(&range.file_id))
            {
                Some(overlay) => overlays
                    .entry((*overlay).clone())
                    .or_default()
                    .push(diagnostic),
                None => app.push(diagnostic),
            }
        }
        (app, overlays)
    }

    /// Sets the overlays: directories the walk does not reach (under the
    /// app's `.encore`, say) whose files are parsed with the app's all the
    /// same, each holding a system test suite of its own, which is hidden
    /// ([`crate::ir::Suite::hidden`]). The daemon writes one for a run that
    /// is not the app's, such as a one-off test an agent wrote.
    ///
    /// An overlay's files are taken as they are when it is set, and again
    /// whenever the app is walked: the watcher does not see them. What is
    /// wrong in one is not the app's: it is in
    /// [`SessionOutput::overlay_diagnostics`]. Only its suite's files and
    /// sources are taken (and a Rust suite's `Cargo.toml`): a project file
    /// of another kind there would change which modules and packages the
    /// app has.
    pub fn set_overlays(&mut self, overlays: impl IntoIterator<Item = PathBuf>) {
        let overlays: BTreeSet<PathBuf> = overlays.into_iter().collect();
        let names: Vec<String> = overlays
            .iter()
            .map(|dir| dir.to_string_lossy().into_owned())
            .collect();
        self.overlays = overlays;
        if *self.ws.overlays(&self.db) != names {
            self.ws.set_overlays(&mut self.db).to(names);
        }
        let mut set_changed = false;
        let mut gomod_changed = false;
        self.reconcile_walk(&mut set_changed, &mut gomod_changed);
        if set_changed {
            self.sync_file_set();
        }
        self.refresh_go_deps(gomod_changed);
    }

    /// The overlays, as last set.
    pub fn overlays(&self) -> &BTreeSet<PathBuf> {
        &self.overlays
    }

    /// Where the app declares its secrets, and whether that list can be
    /// trusted to be all of them.
    ///
    /// `complete` is false when the app has errors: a file that does not parse
    /// contributes no declarations, so a name missing from the list may be
    /// declared in the part that could not be read.
    pub fn secret_declarations(&self) -> SecretDeclarations {
        let (diagnostics, _) = self.split_diagnostics(diagnostics(&self.db, self.ws));
        SecretDeclarations {
            declarations: crate::secrets::declarations(&self.db, self.ws),
            complete: !diagnostics
                .iter()
                .any(|d| d.severity == crate::ir::Severity::Error),
        }
    }

    /// Builds the watcher pre-filter from the current ignore rules and watch set.
    pub fn watch_filter(&self) -> WatchFilter {
        // A body edit changes none of the indexed paths. Attach the
        // current roots and directories separately on every publication.
        self.watch_base
            .get_or_init(|| {
                WatchFilter::new(
                    self.rules.app_root(&self.db),
                    self.rules.entries(&self.db),
                    &self.widened_watch_set(),
                )
            })
            .clone()
            .with_roots(self.adopted.iter().map(|m| m.dir.clone()).collect())
            .with_asset_dirs(self.embed_dirs.iter().cloned().collect())
            .with_migration_dirs(self.migration_dirs.iter().cloned().collect())
            .with_config_dirs(self.config_dirs.iter().cloned().collect())
            .with_spec_dirs(self.spec_dirs.iter().cloned().collect())
    }

    /// Paths watched in addition to those derived from the database. Keep
    /// these separate so checking a batch for changes doesn't have to copy
    /// the paths of every source file.
    fn extra_watch_paths(&self) -> WatchSet {
        let mut extra = WatchSet::default();
        // Referenced specs may not exist yet. The local module manifests
        // (e.g. go.work) likewise matter even before they are created.
        for path in self.spec_files.iter().chain(&self.local.manifests) {
            if let Some(parent) = path.parent() {
                extra.dirs.push(parent.to_string_lossy().into_owned());
            }
            extra.files.push(path.to_string_lossy().into_owned());
        }
        for dir in self
            .spec_dirs
            .iter()
            .chain(&self.embed_dirs)
            .chain(&self.migration_dirs)
            .chain(&self.config_dirs)
        {
            extra.dirs.push(dir.to_string_lossy().into_owned());
        }
        extra
    }

    fn widened_watch_set(&self) -> WatchSet {
        self.watch_set_with(self.extra_watch_paths())
    }

    fn watch_set_with(&self, extra: WatchSet) -> WatchSet {
        let ws = watched_paths(&self.db, self.ws, self.rules, self.embeds);
        let mut files: BTreeSet<String> = ws.files.into_iter().collect();
        let mut dirs: BTreeSet<String> = ws.dirs.into_iter().collect();
        files.extend(extra.files);
        dirs.extend(extra.dirs);
        // go.sum next to each go.mod: not a workspace file, but a change to it
        // changes what `go list` resolves (see `refresh_go_deps`).
        for (path, sf) in &self.files {
            if sf.role(&self.db) == FileRole::GoMod
                && let Some(parent) = path.parent()
            {
                files.insert(parent.join("go.sum").to_string_lossy().into_owned());
            }
        }
        WatchSet {
            files: files.into_iter().collect(),
            dirs: dirs.into_iter().collect(),
        }
    }

    /// The revision covers all database inputs, including the files that
    /// determine [`watched_paths`] and the `go.sum` paths. Record only what the
    /// session keeps outside the database alongside it.
    fn state(&self) -> SessionState {
        SessionState {
            revision: salsa::plumbing::current_revision(&self.db),
            warnings: self.warnings.clone(),
            dep_warnings: self.dep_warnings.clone(),
            extra_paths: self.extra_watch_paths(),
        }
    }

    fn changed_since(&self, before: SessionState) -> bool {
        if salsa::plumbing::current_revision(&self.db) != before.revision
            || self.warnings != before.warnings
            || self.dep_warnings != before.dep_warnings
        {
            return true;
        }

        // With the same revision, both sets have the same database paths.
        // An extra path may already be watched, so compare the full sets
        // only if the extra paths differ.
        let extra = self.extra_watch_paths();
        extra != before.extra_paths
            && self.watch_set_with(extra) != self.watch_set_with(before.extra_paths)
    }

    /// Applies a batch of changed paths, updating only the affected salsa
    /// inputs. Re-walk when ignore rules or config references may change
    /// which files belong to the app. Ordinary edits update a single file's
    /// input in place, so an unchanged file never re-parses. An app config
    /// file's change lists its directory again, and nothing else.
    ///
    /// Returns whether that changed anything the output or the watch set is
    /// made of. Nothing does when each path is as the session last read it:
    /// a change it was told of, reported again by the watcher, or a file
    /// saved unchanged.
    pub fn apply_changes(&mut self, paths: &[PathBuf]) -> bool {
        let before = self.state();
        self.take_in(paths);
        self.changed_since(before)
    }

    /// [`apply_changes`](Self::apply_changes)' work.
    fn take_in(&mut self, paths: &[PathBuf]) {
        let mut rewalk = false;
        let mut set_changed = false;
        let mut gomod_changed = false;
        // A change to an embedded file, or anywhere a new one could appear.
        let embeds_changed = paths.iter().any(|p| self.is_embed_relevant(p));
        // Anything in, or above, a referenced spec directory.
        let specs_touched = paths.iter().any(|p| self.is_spec_relevant(p));
        // A migration added, removed or renamed.
        let migrations_changed = paths
            .iter()
            .any(|p| self.migration_dirs.iter().any(|dir| p.starts_with(dir)));
        // An app config file written, made or removed.
        let config_files: Vec<PathBuf> = paths
            .iter()
            .filter(|p| encore_appconfig::files::is_config_file(p))
            .cloned()
            .collect();

        // Whether JavaScript is source depends on the TypeScript beside it:
        // `x.ts` coming or going reclassifies `x.js`, unless the ignore rules
        // keep `x.js` out, as they keep the watcher from naming it.
        let mut paths = paths.to_vec();
        let siblings: Vec<PathBuf> = paths
            .iter()
            .flat_map(|path| {
                let mut outputs = crate::compiled_javascript(path);
                // A tracked output may need removing. An untracked one
                // can only become source if the TypeScript is gone and
                // the JavaScript exists. Check before compiling ignore rules.
                if !outputs.is_empty() {
                    let source_exists = path.is_file();
                    outputs.retain(|js| {
                        self.files.contains_key(js) || (!source_exists && js.is_file())
                    });
                }
                outputs
            })
            .collect();
        if !siblings.is_empty() {
            let ignore = crate::watch::CompiledIgnore::build(
                self.rules.app_root(&self.db),
                self.rules.entries(&self.db),
            );
            let mut seen: BTreeSet<PathBuf> = paths.iter().cloned().collect();
            for sibling in siblings {
                if !ignore.is_ignored(&sibling) && seen.insert(sibling.clone()) {
                    paths.push(sibling);
                }
            }
        }

        for path in &paths {
            // Either changes which directories the walk skips.
            if is_ignore_file(path) || crate::discover::is_virtualenv_marker(path) {
                rewalk = true;
                continue;
            }
            // A directory moved in, out or away as a whole is one event for
            // the directory: what it holds, or held, is found by walking again.
            // Paths sort by component, so any descendants follow the path
            // immediately. Exclude the exact file when checking a normal edit.
            if path.is_dir()
                || self
                    .files
                    .range::<PathBuf, _>((Excluded(path), Unbounded))
                    .next()
                    .is_some_and(|(file, _)| file.starts_with(path))
            {
                rewalk = true;
                continue;
            }
            // A `go.work` decides which local modules there are, and — like
            // go.sum — what `go list` resolves.
            if self.local.manifests.contains(path) {
                rewalk = true;
                gomod_changed = true;
                continue;
            }
            // go.sum is not a workspace file (nothing parses it), but its
            // content changes what `go list` resolves — it is a dependency
            // event, like the go.mod edits below.
            if path.file_name().is_some_and(|n| n == "go.sum") {
                gomod_changed = true;
                continue;
            }
            // Files already tracked keep their role — a spec file's role is
            // not derivable from its path alone. New paths are classified by
            // name; an unclassifiable new path still matters if the configs
            // reference it (a spec file created after being referenced, or a
            // `.proto` appearing in a referenced dir): reconcile via re-walk.
            // JavaScript is classified afresh, as the files beside it change
            // whether it is source; a tracked file no longer is drops out.
            let tracked = self.files.get(path).copied();
            let role = match tracked {
                Some(sf) if !crate::is_javascript(path) => sf.role(&self.db),
                _ => match self.file_role(path).filter(|role| self.admits(path, *role)) {
                    Some(role) => role,
                    None => {
                        if tracked.is_some() {
                            self.files.remove(path);
                            set_changed = true;
                        }
                        if self.is_spec_relevant(path) {
                            rewalk = true;
                        }
                        continue;
                    }
                },
            };
            // A file the walk would no longer find (made a symlink, or moved
            // behind one) is gone, as it would be from a fresh seed.
            let text = match self.walk_finds(path) {
                true => read_text(path),
                false => None,
            };
            // For an existing service only the inputs to referenced_spec_files
            // and dotenv_files can change what a walk finds. Reuse the parsed
            // service on each side of the edit, including whether it parsed at
            // all: an invalid service contributes no specs or dotenv directory.
            if !rewalk
                && role == FileRole::EncoreService
                // walk_finds permits symlinks for referenced specs. A service
                // config that doubles as a spec still needs the regular walk.
                && !self.spec_files.contains(path)
                && let Some(file) = tracked
                && let Some(text) = text
            {
                if file.text(&self.db) != &text {
                    let references = |db: &Database| {
                        crate::queries::service(db, file).map(|svc| {
                            (
                                svc.api,
                                svc.client_graphql,
                                svc.frontend.map(|fe| fe.gateway_graphql),
                            )
                        })
                    };
                    let before = references(&self.db);
                    self.upsert_file(path, role, text, &mut set_changed, &mut gomod_changed);
                    rewalk = before != references(&self.db);
                }
                continue;
            }

            // A config edit can change which spec files are referenced. For
            // existing app manifests only a change to local module discovery
            // needs a walk. Workspace manifests were handled above.
            if !rewalk {
                rewalk = match role {
                    FileRole::EncoreService
                    | FileRole::EncoreFrontend
                    | FileRole::EncoreSystest
                    | FileRole::AppManifest
                    | FileRole::GoMod => true,
                    FileRole::PackageJson | FileRole::PyProject | FileRole::CargoToml => {
                        !path.starts_with(&self.app_root)
                            || self.spec_files.contains(path)
                            || !tracked.zip(text.as_deref()).is_some_and(|(file, after)| {
                                crate::discover::same_module_discovery(
                                    role,
                                    file.text(&self.db),
                                    after,
                                )
                            })
                    }
                    _ => false,
                };
            }
            match text {
                Some(text) => {
                    self.upsert_file(path, role, text, &mut set_changed, &mut gomod_changed)
                }
                // Unreadable / deleted: drop it from the workspace.
                None => {
                    if self.files.remove(path).is_some() {
                        set_changed = true;
                        if role == FileRole::GoMod {
                            gomod_changed = true;
                        }
                    }
                }
            }
        }

        if rewalk {
            self.reconcile_walk(&mut set_changed, &mut gomod_changed);
        }

        if set_changed {
            self.sync_file_set();
        }
        // An edit can add the first import of a local module.
        self.adopt_local_modules();

        self.refresh_go_deps(gomod_changed);
        self.refresh_embeds(embeds_changed);
        self.refresh_migrations(migrations_changed);
        // An ignore file's edit can (un)ignore a config file.
        self.refresh_config_files(&config_files, rewalk);
        // A walk may have changed which spec directories are referenced.
        if specs_touched || rewalk {
            self.refresh_spec_dirs();
        }
    }

    /// Takes in whatever changed, when what did is not known: the watcher
    /// fell behind and dropped events. The app is walked again and all that
    /// is derived from its files is refreshed, as a changed ignore file,
    /// `go.sum`, embedded file, migration and config file each would have
    /// it; only the files whose text changed re-parse. Returns whether that
    /// changed anything, as [`apply_changes`](Self::apply_changes) does.
    pub fn rescan(&mut self) -> bool {
        let before = self.state();
        self.walk_again();
        self.changed_since(before)
    }

    /// [`rescan`](Self::rescan)'s work.
    fn walk_again(&mut self) {
        let mut set_changed = false;
        // `go.sum` is no workspace file: the walk cannot tell it changed.
        let mut gomod_changed = true;
        self.reconcile_walk(&mut set_changed, &mut gomod_changed);
        if set_changed {
            self.sync_file_set();
        }
        self.adopt_local_modules();
        self.refresh_go_deps(gomod_changed);
        self.refresh_embeds(true);
        self.refresh_migrations(true);
        self.refresh_config_files(&[], true);
        self.refresh_spec_dirs();
    }

    /// Looks at the referenced API spec directories again, and tells the
    /// workspace if any is not as it was: made, removed, or given its first
    /// `.proto` or lost its last.
    fn refresh_spec_dirs(&mut self) {
        let states: Vec<crate::validate::SpecDirState> = self
            .spec_dirs
            .iter()
            .map(|dir| crate::validate::SpecDirState::look(dir))
            .collect();
        if *self.ws.spec_dirs(&self.db) != states {
            self.ws.set_spec_dirs(&mut self.db).to(states);
        }
    }

    /// Lists the config files of the directories configs are declared in
    /// into the workspace again: every directory when `force`d (the ignore
    /// rules may have changed) or when the edit changed which directories
    /// there are, else those `changed` paths are in. Each file is a salsa
    /// input, so only the configs whose files changed recompute.
    fn refresh_config_files(&mut self, changed: &[PathBuf], force: bool) {
        let _span = trace::span!("refresh_config_files");
        let dirs: BTreeSet<PathBuf> = crate::config_values::config_dirs(&self.db, self.ws)
            .iter()
            .map(PathBuf::from)
            .collect();
        let only: Option<BTreeSet<PathBuf>> = (!force && dirs == self.config_dirs).then(|| {
            changed
                .iter()
                .filter_map(|p| p.parent())
                .filter(|dir| dirs.contains(*dir))
                .map(Path::to_path_buf)
                .collect()
        });
        self.config_dirs = dirs;
        if only.as_ref().is_some_and(BTreeSet::is_empty) {
            return;
        }
        let ignore = crate::watch::CompiledIgnore::build(
            self.rules.app_root(&self.db),
            self.rules.entries(&self.db),
        );
        crate::config_values::refresh(&mut self.db, self.ws, only.as_ref(), &|path| {
            ignore.is_ignored(path)
        });
    }

    /// Every declared config's value for `target`, resolved from the config
    /// files as last applied, and what is wrong with them.
    pub fn config_values(
        &self,
        target: &encore_appconfig::files::Target,
    ) -> encore_appconfig::files::Resolution {
        crate::config_values::config_values(&self.db, self.ws, target.clone()).clone()
    }

    /// The same values as [`Self::config_values`], shared with the session
    /// so a revision can keep them across subsequent edits.
    pub fn shared_config_values(
        &self,
        target: &encore_appconfig::files::Target,
    ) -> Arc<encore_appconfig::files::Resolution> {
        crate::config_values::shared_config_values(&self.db, self.ws, target.clone()).clone()
    }

    /// The configs the app declares, each with its schema.
    pub fn config_decls(&self) -> Vec<encore_appconfig::files::Decl> {
        crate::config_values::declared_configs(&self.db, self.ws)
            .iter()
            .map(|c| c.decl.clone())
            .collect()
    }

    /// The environment names the config files have `@<name>` overlays for.
    pub fn config_env_names(&self) -> Vec<String> {
        crate::config_values::config_env_names(&self.db, self.ws)
    }

    /// What is wrong with the config files in every environment they could be
    /// used in.
    pub fn config_check(&self) -> encore_appconfig::files::Check {
        crate::config_values::config_check(&self.db, self.ws).clone()
    }

    /// What the app's policies make of it: [`SessionOutput::policy`] alone,
    /// without computing the rest of the output.
    pub fn policy_report(&self) -> crate::ir::PolicyReport {
        crate::policy::policy_report(&self.db, self.ws).clone()
    }

    /// The app's policies, each with where it is declared and how many
    /// subjects break it.
    pub fn policy_list(&self) -> Vec<(crate::ir::Policy, Option<crate::ir::SourceLocation>, u32)> {
        crate::policy::list(&self.db, self.ws)
    }

    /// Checks and evaluates one expression as a policy's would be, for the
    /// subject `subject` names, if any, in the domain `domain`.
    pub fn policy_eval(
        &self,
        expression: &str,
        subject: Option<&str>,
        domain: &str,
    ) -> Result<encore_policy::eval::Evaluated, String> {
        crate::policy::eval(&self.db, self.ws, expression, subject, domain)
    }

    /// Lists the SQL databases' migrations directories into the workspace
    /// again when `force`d (a change under one), or when the edit changed
    /// which directories there are or how one is laid out (its database's
    /// `source`). The listing is a salsa input, so only what reads it
    /// recomputes: metadata assembly and the directory check.
    fn refresh_migrations(&mut self, force: bool) {
        let _span = trace::span!("refresh_migrations");
        let wanted = crate::migrations::migration_dirs(&self.db, self.ws);
        let listed = self
            .ws
            .migrations(&self.db)
            .iter()
            .map(|listed| (&listed.dir, listed.layout));
        if !force && listed.eq(wanted.iter().map(|(dir, layout)| (dir, *layout))) {
            return;
        }
        let dirs: BTreeSet<PathBuf> = wanted.iter().map(|(dir, _)| PathBuf::from(dir)).collect();
        self.migration_dirs = dirs;
        crate::migrations::refresh(&mut self.db, self.ws);
    }

    /// A config value can also be a source input. In that case a daemon
    /// publishing config updates must refresh the parsed snapshot too.
    pub fn config_affects_parse(&self, path: &Path) -> bool {
        self.files.contains_key(path) || self.is_spec_relevant(path) || self.is_embed_relevant(path)
    }

    /// The watcher covers whole directories to catch new assets. A source
    /// edit beside `//go:embed *.html` needn't re-read every embedded file.
    /// Changes to the directives themselves are checked in `refresh_embeds`.
    fn is_embed_relevant(&self, path: &Path) -> bool {
        if self.embed_dirs.iter().any(|dir| path.starts_with(dir))
            && self
                .embed_directives
                .iter()
                .any(|directive| directive.may_match(path))
        {
            return true;
        }
        // Files supplied through set_embeds may have no directive.
        self.embeds
            .files(&self.db)
            .iter()
            .any(|e| Path::new(&e.path) == path)
    }

    /// Re-expands the `//go:embed` directives into the embedded-file set:
    /// when they changed (an edit added, dropped or rewrote one), or when
    /// `force`d because an embedded file or directory changed on disk. The
    /// files are read and hashed here — the session owns the disk — and land
    /// in the [`EmbedContents`] input, which the fingerprints read.
    fn refresh_embeds(&mut self, force: bool) {
        let _span = trace::span!("refresh_embeds");
        let directives = crate::go::deps::go_embeds(&self.db, self.ws).clone();
        if !force && directives == self.embed_directives {
            return;
        }
        let mut files = Vec::new();
        let mut dirs = BTreeSet::new();
        for directive in &directives {
            let dir = directive.dir();
            for pattern in &directive.patterns {
                dirs.insert(crate::go::embed::pattern_base(dir, pattern));
            }
            for path in crate::go::embed::expand(dir, &directive.patterns) {
                let Ok(bytes) = std::fs::read(&path) else {
                    continue;
                };
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                bytes.hash(&mut hasher);
                files.push(EmbeddedFile {
                    embedder: directive.embedder.clone(),
                    path: path.to_string_lossy().into_owned(),
                    hash: hasher.finish(),
                });
            }
        }
        self.embed_directives = directives;
        self.embed_dirs = dirs;
        self.set_embeds(files);
    }

    /// Publishes the session's file set to the workspace and the Go mirror.
    fn sync_file_set(&mut self) {
        self.watch_base.take();
        let files: Vec<SourceFile> = self.files.values().copied().collect();
        self.go.sync(&mut self.db, &files);
        self.ts.sync(&mut self.db, &files);
        self.ws.set_files(&mut self.db).to(files);
    }

    /// Brings in the local modules the app imports (ADR 0005): the files of
    /// each candidate module that an app file imports join the workspace, so
    /// the app is parsed — and live-reloaded — against the local copy. Repeats
    /// until nothing new is imported, since an adopted module's own imports
    /// can reach another.
    ///
    /// Driven by the imports rather than by the candidates alone because a
    /// `go.work` can name every module of a monorepo; walking the ones this
    /// app does not use would parse, and report the resources of, code that
    /// is not part of it.
    fn adopt_local_modules(&mut self) {
        let _span = trace::span!("adopt_local_modules");
        loop {
            // Only look for imports in languages with a local module left to
            // adopt. A module we add can introduce new imports on the next pass.
            let go_imports =
                LazyCell::new(|| encore_gotypes::external_import_paths(&self.db, self.go.ws));
            let npm_imports =
                LazyCell::new(|| crate::ts::deps::unresolved_packages(&self.db, self.ws));
            let py_imports =
                LazyCell::new(|| crate::py::deps::py_unresolved_modules(&self.db, self.ws));
            let wanted: Vec<LocalModule> = self
                .local
                .modules
                .iter()
                .filter(|m| !self.adopted.iter().any(|a| a.dir == m.dir))
                .filter(|m| match m.kind {
                    LocalModuleKind::Go => m.names.iter().any(|module| {
                        go_imports.iter().any(|path| {
                            // Go puts an import in the module with the longest
                            // path it is in, and no local module is Encore's
                            // own: `replace sdk.encore.dev => …` does not
                            // provide `sdk.encore.dev/v2`'s packages.
                            let in_module = **path == **module
                                || path
                                    .strip_prefix(module.as_str())
                                    .is_some_and(|rest| rest.starts_with('/'));
                            in_module && !crate::go_workspace::golist_facts::in_runtime_module(path)
                        })
                    }),
                    LocalModuleKind::Npm => m.names.iter().any(|n| npm_imports.contains(n)),
                    LocalModuleKind::Python => m.names.iter().any(|n| py_imports.contains(n)),
                    LocalModuleKind::Cargo => true,
                })
                .cloned()
                .collect();
            if wanted.is_empty() {
                return;
            }

            let mut walk = WalkResult::default();
            walk_modules(&wanted, &mut walk);
            self.warnings.extend(walk.warnings);
            let (mut set_changed, mut gomod_changed) = (false, false);
            for (path, (role, text)) in walk.files {
                self.upsert_file(&path, role, text, &mut set_changed, &mut gomod_changed);
            }
            if !walk.ignores.is_empty() {
                let mut entries = self.rules.entries(&self.db).clone();
                entries.extend(walk.ignores);
                self.rules.set_entries(&mut self.db).to(entries);
            }
            self.adopted.extend(wanted);
            self.sync_file_set();
        }
    }

    /// The role of a path not yet tracked: [`crate::app_file_role`]'s, against
    /// the app root or the adopted local module the path lies in (see
    /// [`crate::rooted_file_role`]).
    fn file_role(&self, path: &Path) -> Option<FileRole> {
        crate::rooted_file_role(
            &self.app_root,
            self.adopted.iter().map(|m| m.dir.as_path()),
            path,
        )
    }

    /// Whether a new file of `role` at `path` joins the workspace: anything
    /// under the app root, and only an adopted local module's own roles under
    /// it — the rule its walk applies. Only a file the walk would find, at
    /// that: a regular file, reached from its root through directories, not
    /// symlinks. A change names what a symlink leads to as readily as what is
    /// in the checkout.
    fn admits(&self, path: &Path, role: FileRole) -> bool {
        if path.starts_with(&self.app_root) {
            return walked_to(&self.app_root, path);
        }
        self.adopted
            .iter()
            .any(|m| m.contributes(path, role) && walked_to(&m.dir, path))
    }

    /// Whether the seed's walk would find the tracked `path` where it is now
    /// (see [`walked_to`]): from the app root, or the adopted local module's
    /// directory it is in. A spec file a config names is read wherever it
    /// is, as the seed reads it.
    fn walk_finds(&self, path: &Path) -> bool {
        let is_gql_query = self
            .files
            .get(path)
            .is_some_and(|sf| sf.role(&self.db) == FileRole::GraphQlQuery);
        if !is_gql_query && self.spec_files.contains(path) {
            return true;
        }
        if path.starts_with(&self.app_root) {
            return walked_to(&self.app_root, path);
        }
        if let Some(overlay) = self.overlays.iter().find(|o| path.starts_with(o)) {
            return walked_to(overlay, path);
        }
        match self.adopted.iter().find(|m| path.starts_with(&m.dir)) {
            Some(module) => walked_to(&module.dir, path),
            None => true,
        }
    }

    /// Whether a path the classifier doesn't recognize is nonetheless
    /// parser-relevant because the configs reference it: a referenced spec
    /// file, any path under a referenced proto dir / include root, or a
    /// directory holding one (moved or deleted, it takes that with it).
    fn is_spec_relevant(&self, path: &Path) -> bool {
        self.spec_files.contains(path)
            || self
                .spec_dirs
                .iter()
                .any(|dir| path.starts_with(dir) || dir.starts_with(path))
    }

    /// Replaces the embedded-file set (see [`ParseSession::refresh_embeds`]).
    pub fn set_embeds(&mut self, files: Vec<EmbeddedFile>) {
        if self.embeds.files(&self.db) != &files {
            self.watch_base.take();
            self.embeds.set_files(&mut self.db).to(files);
        }
    }

    /// Refreshes the build list dependency packages are found through: at
    /// seed, and when a `go.mod`/`go.sum`/`go.work` changes (`force`). A new
    /// import needs no listing — its package is found through the build list
    /// as it is — unless its module has not been downloaded: then it is, and
    /// the list is made again.
    ///
    /// Lists in the synthesized workspace of each group of the app's modules
    /// (see [`crate::go_workspace::golist_facts::module_graph`]), from the
    /// listing kept on disk when nothing it was read from has changed —
    /// blocking, so guarded to those events, never a body edit. Without a
    /// resolvable Encore installation it degrades silently to
    /// app-plus-runtime analysis; a failed list is surfaced in the output's
    /// warnings.
    fn refresh_go_deps(&mut self, force: bool) {
        let _span = trace::span!("refresh_go_deps");
        // Only the seed's own call can use the seed's list. Whichever way this
        // goes, the list is waited for before this returns: dropped unused,
        // it is joined (see `DepPrefetch`).
        let prefetched = self.dep_prefetch.take();
        let ext = {
            let _span = trace::span!("external_import_paths");
            encore_gotypes::external_import_paths(&self.db, self.go.ws)
        };
        if ext.is_empty() {
            return;
        }

        // The app's own modules only: listing one follows its imports into
        // any local root, whose modules are not listed separately.
        let app_modules = self.go_modules();
        if force || self.dep_listing.is_none() {
            let prefetched = prefetched.and_then(|p| {
                let _span = trace::span!("go_list_wait");
                p.listing_of(&app_modules)
            });
            let listing = prefetched.unwrap_or_else(|| list_go_deps(&app_modules, false));
            self.apply_dep_listing(listing);
        }

        if self.dep_imports.as_ref() == Some(&ext) {
            return;
        }
        let missing = self.undownloaded_modules(&ext);
        self.dep_imports = Some(ext);
        if missing.is_empty() {
            return;
        }
        let downloaded = match app_modules.first() {
            Some(first) => crate::go_workspace::golist_facts::download_modules(first, &missing),
            None => return,
        };
        match downloaded {
            Ok(()) => {
                let listing = list_go_deps(&app_modules, true);
                self.apply_dep_listing(listing);
            }
            Err(err) => self.dep_warnings.push(format!(
                "downloading Go modules {}: {err}",
                missing.join(", ")
            )),
        }
    }

    /// Takes in a listing of the build list. One that failed altogether keeps
    /// the build list there was, rather than clobbering it with nothing.
    fn apply_dep_listing(&mut self, listing: DepListing) {
        self.dep_warnings = listing.warnings;
        if let Some(found) = listing.listing {
            let _span = trace::span!("set_module_graph");
            self.go
                .set_module_graph(&mut self.db, &found, &listing.kept);
            self.dep_listing = Some(found);
            self.dep_kept = listing.kept;
        }
    }

    /// The modules of the build list that `imports` are in but that have not
    /// been downloaded, as `path@version` to download them by.
    fn undownloaded_modules(&self, imports: &BTreeSet<std::sync::Arc<str>>) -> Vec<String> {
        let Some(modules) = self.dep_listing.as_ref().map(|l| &l.modules) else {
            return Vec::new();
        };
        let mut missing = BTreeSet::new();
        for import in imports {
            let module = modules
                .iter()
                .filter(|m| {
                    **import == *m.path
                        || import
                            .strip_prefix(m.path.as_str())
                            .is_some_and(|rest| rest.starts_with('/'))
                })
                .max_by_key(|m| m.path.len());
            if let Some(module) = module.filter(|m| m.dir.is_none()) {
                missing.extend(module.version_ref.clone());
            }
        }
        missing.into_iter().collect()
    }

    /// Inserts a new file's input or updates an existing one's text (only when
    /// the text actually changed, so salsa can backdate no-op saves).
    fn upsert_file(
        &mut self,
        path: &Path,
        role: FileRole,
        text: String,
        set_changed: &mut bool,
        gomod_changed: &mut bool,
    ) {
        if !self.go_runtime_loaded && may_import_go_package(role, &text) {
            self.go.load_runtime(&mut self.db);
            self.go_runtime_loaded = true;
        }
        match self.files.get(path).copied() {
            Some(sf) => {
                let unchanged = sf.text(&self.db) == &text;
                if !unchanged {
                    // The Go mirror sees the same edit (it no-ops for files it
                    // does not hold), and a go.mod edit re-derives the module
                    // table.
                    self.go
                        .set_text(&mut self.db, &path.to_string_lossy(), &text);
                    self.ts
                        .set_text(&mut self.db, &path.to_string_lossy(), &text);
                    if role == FileRole::GoMod {
                        *set_changed = true;
                        *gomod_changed = true;
                    }
                    // What TypeScript imports resolve to: the mirror rebuilds
                    // its resolver on the next sync.
                    if matches!(role, FileRole::PackageJson | FileRole::TsConfig) {
                        *set_changed = true;
                    }
                    sf.set_text(&mut self.db).to(text);
                }
            }
            None => {
                let sf = session_file(&self.db, path, text, role, self.next_file_id);
                self.next_file_id += 1;
                self.files.insert(path.to_path_buf(), sf);
                *set_changed = true;
                if role == FileRole::GoMod {
                    *gomod_changed = true;
                }
            }
        }
    }

    /// Re-walks the app and reconciles the file set and ignore rules against it,
    /// adding new files, removing vanished ones, and updating changed contents.
    fn reconcile_walk(&mut self, set_changed: &mut bool, gomod_changed: &mut bool) {
        let mut walk = walk_app_with_specs(&self.app_root, self.files.len());
        // The adopted local modules that are still candidates, walked afresh
        // so their files count as present; a module no longer named drops out.
        self.adopted
            .retain(|a| walk.local.modules.iter().any(|m| m.dir == a.dir));
        walk_modules(&self.adopted, &mut walk);
        for overlay in &self.overlays {
            walk_overlay(overlay, &mut walk);
        }
        self.warnings = walk.warnings;
        self.watch_base.take();
        self.spec_files = walk.spec_files;
        self.spec_dirs = walk.spec_dirs;
        self.local = walk.local;

        // Drop files no longer present in the walk (newly ignored or deleted).
        let present: std::collections::BTreeSet<&PathBuf> = walk.files.keys().collect();
        let stale: Vec<PathBuf> = self
            .files
            .keys()
            .filter(|p| !present.contains(p))
            .cloned()
            .collect();
        for path in stale {
            self.files.remove(&path);
            *set_changed = true;
        }
        // Add new files and update changed ones.
        for (path, (role, text)) in walk.files {
            self.upsert_file(&path, role, text, set_changed, gomod_changed);
        }

        if self.rules.entries(&self.db) != &walk.ignores {
            self.rules.set_entries(&mut self.db).to(walk.ignores);
        }
    }
}

/// Reads a file to a string, returning `None` (rather than erroring) if it is
/// missing or unreadable.
/// Whether a walk from `root` that follows no symlink finds `path`, a file
/// below it: every directory on the way a directory, none of them one the
/// walk skips ([`crate::discover::is_skipped_dir`]), and `path` a regular
/// file. `root` itself may be reached however it is.
pub(crate) fn walked_to(root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let mut at = root.to_path_buf();
    let mut parts = rel.components().peekable();
    while let Some(part) = parts.next() {
        at.push(part);
        let Ok(meta) = std::fs::symlink_metadata(&at) else {
            return false;
        };
        let ok = match parts.peek() {
            Some(_) => meta.is_dir() && !crate::discover::is_skipped_dir(&at),
            None => meta.is_file(),
        };
        if !ok {
            return false;
        }
    }
    true
}

fn read_text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Walks `app_root` with the shared `app_walker`, collecting parseable source
/// files and the contents of every `.gitignore` / `.encoreignore`; the walker
/// honors those, so ignored sources never appear.
fn walk_app(app_root: &Path, previous_files: usize) -> WalkResult {
    let mut walk = WalkResult::default();
    walk_roots(&[(app_root, None)], &mut walk, previous_files);
    walk
}

/// Walk the modules together so we start and join one set of walker
/// threads for the batch, even when it contains many small packages.
fn walk_modules(modules: &[LocalModule], walk: &mut WalkResult) {
    let roots: Vec<_> = modules.iter().map(|m| (m.dir.as_path(), Some(m))).collect();
    walk_roots(&roots, walk, 0);
}

/// Walks every parseable file (only those its module contributes, when
/// walking local modules) and every ignore file into `walk`.
///
/// Read small trees on the caller and larger trees on the walker's threads.
/// Sort the results so that the walk comes out the same in either case.
fn walk_roots(
    roots: &[(&Path, Option<&LocalModule>)],
    walk: &mut WalkResult,
    previous_files: usize,
) {
    enum Found {
        File(PathBuf, FileRole, String),
        /// With its rank in [`crate::watch::IGNORE_FILE_NAMES`].
        Ignore(usize, IgnoreFileContent),
        Warning(String),
    }
    let Some(&(first, _)) = roots.first() else {
        return;
    };
    let mut walker = app_walker(first);
    for &(root, _) in &roots[1..] {
        walker.add(root);
    }
    let indices: BTreeMap<_, _> = roots
        .iter()
        .enumerate()
        .skip(1)
        .map(|(i, &(root, _))| (root, i))
        .collect();
    let found: Vec<_> = roots
        .iter()
        .map(|_| std::sync::Mutex::new(Vec::new()))
        .collect();
    let visit = |result: Result<ignore::DirEntry, ignore::Error>| {
        // Depth is relative to the starting root. A module can be
        // nested in another, so a prefix match alone is ambiguous.
        // Keep pathless warnings with the first root.
        let i = if indices.is_empty() {
            0
        } else {
            let root = match &result {
                Ok(entry) => entry.path().ancestors().nth(entry.depth()),
                Err(err) => error_root(err),
            };
            root.and_then(|path| indices.get(path))
                .copied()
                .unwrap_or(0)
        };
        let (root, module) = roots[i];
        if let Some(item) = walk_entry(root, module, result) {
            found[i].lock().expect("walk results poisoned").push(item);
        }
        ignore::WalkState::Continue
    };

    // Starting and joining workers can take longer than reading a small app.
    // Probe a single tree unless we already know it was large. Buffer only
    // directory entries so falling back never reads a source file twice.
    const PARALLEL_AT: usize = 32;
    let small = (roots.len() == 1 && previous_files < PARALLEL_AT)
        .then(|| walker.build().take(PARALLEL_AT).collect::<Vec<_>>())
        .filter(|entries| entries.len() < PARALLEL_AT && entries.iter().all(Result::is_ok));
    if let Some(entries) = small {
        for entry in entries {
            visit(entry);
        }
    } else {
        walker.build_parallel().run(|| Box::new(&visit));
    }

    // The walker wraps I/O errors with a path and a depth in either order.
    fn error_root(error: &ignore::Error) -> Option<&Path> {
        let path = match error {
            ignore::Error::WithPath { path, .. } => path,
            ignore::Error::WithDepth { err, .. } => match err.as_ref() {
                ignore::Error::WithPath { path, .. } => path,
                _ => return None,
            },
            _ => return None,
        };
        path.ancestors().nth(error.depth()?)
    }

    /// What one entry of the walk is, if it is anything.
    fn walk_entry(
        root: &Path,
        module: Option<&LocalModule>,
        result: Result<ignore::DirEntry, ignore::Error>,
    ) -> Option<Found> {
        let entry = match result {
            Ok(entry) => entry,
            Err(err) => return Some(Found::Warning(format!("skipping: {err}"))),
        };
        let path = entry.path();
        if let Some(rank) = crate::watch::ignore_file_rank(path) {
            return Some(match read_text(path) {
                Some(text) => {
                    let base_dir = path.parent().unwrap_or(root).to_string_lossy().into_owned();
                    Found::Ignore(rank, IgnoreFileContent { base_dir, text })
                }
                None => Found::Warning(format!("skipping {}: unreadable", path.display())),
            });
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            return None;
        }
        let role = crate::app_file_role(root, path)
            .filter(|role| module.is_none_or(|module| module.contributes(path, *role)))?;
        Some(match read_text(path) {
            Some(text) => Found::File(path.to_path_buf(), role, text),
            None => Found::Warning(format!("skipping {}: unreadable", path.display())),
        })
    }

    let WalkResult {
        files,
        ignores,
        warnings,
        ..
    } = walk;
    // Merge in the original root order, regardless of worker scheduling.
    for found in found {
        let (mut found_ignores, mut found_warnings) = (Vec::new(), Vec::new());
        for item in found.into_inner().expect("walk results poisoned") {
            match item {
                Found::File(path, role, text) => {
                    files.insert(path, (role, text));
                }
                Found::Ignore(rank, ignore) => found_ignores.push((rank, ignore)),
                Found::Warning(warning) => found_warnings.push(warning),
            }
        }
        // By directory, and in one directory by precedence: the matcher takes
        // the first decision (see `IGNORE_FILE_NAMES`).
        found_ignores.sort_by(|(ra, a), (rb, b)| (&a.base_dir, ra).cmp(&(&b.base_dir, rb)));
        found_warnings.sort();
        ignores.extend(found_ignores.into_iter().map(|(_, ignore)| ignore));
        warnings.extend(found_warnings);
    }
}

/// Walks an overlay (see [`ParseSession::set_overlays`]) into `walk`: its
/// suite's files and sources, and a Rust suite's crate manifest. Not its
/// ignore files, nor a project file of another kind.
fn walk_overlay(overlay: &Path, walk: &mut WalkResult) {
    let found = walk_app(overlay, 0);
    let suite_configs: Vec<(String, String)> = found
        .files
        .iter()
        .filter(|(_, (role, _))| *role == FileRole::EncoreSystest)
        .map(|(path, (_, text))| (path.to_string_lossy().into_owned(), text.clone()))
        .collect();
    walk.files
        .extend(found.files.into_iter().filter(|(_, (role, _))| {
            matches!(
                role,
                FileRole::EncoreSystest
                    | FileRole::TypeScript
                    | FileRole::Go
                    | FileRole::Rust
                    | FileRole::Python
                    | FileRole::CargoToml
            )
        }));
    let query_refs = referenced_query_files(&suite_configs, &[]);
    walk.warnings.extend(found.warnings);
    walk.warnings.extend(query_refs.warnings);
    walk.spec_dirs.extend(query_refs.dirs);
    for (path, role) in query_refs.files {
        walk.spec_files.insert(path.clone());
        if walk.files.contains_key(&path) {
            continue;
        }
        if let Some(text) = read_text(&path) {
            walk.files.insert(path, (role, text));
        }
    }
}

/// [`walk_app`] followed by the spec pass: peek at the collected configs,
/// resolve the spec files they reference, and read those into the walk too
/// (the session analogue of `discover`'s pass 2).
fn walk_app_with_specs(app_root: &Path, previous_files: usize) -> WalkResult {
    let mut walk = walk_app(app_root, previous_files);

    let manifest_path: PathBuf = app_root
        .join(encore_lib::manifest::AppManifest::RELATIVE_PATH)
        .components()
        .collect();
    let manifest_text = walk.files.get(&manifest_path).map(|(_, text)| text.clone());
    let configs: Vec<(String, String)> = walk
        .files
        .iter()
        .filter(|(_, (role, _))| *role == FileRole::EncoreService)
        .map(|(path, (_, text))| (path.to_string_lossy().into_owned(), text.clone()))
        .collect();

    let suite_configs: Vec<(String, String)> = walk
        .files
        .iter()
        .filter(|(_, (role, _))| *role == FileRole::EncoreSystest)
        .map(|(path, (_, text))| (path.to_string_lossy().into_owned(), text.clone()))
        .collect();
    let frontend_configs: Vec<(String, String)> = walk
        .files
        .iter()
        .filter(|(_, (role, _))| *role == FileRole::EncoreFrontend)
        .map(|(path, (_, text))| (path.to_string_lossy().into_owned(), text.clone()))
        .collect();

    let refs = referenced_spec_files(
        manifest_text.as_deref().map(|text| (app_root, text)),
        &configs,
    );
    let query_refs = referenced_query_files(&suite_configs, &frontend_configs);
    walk.warnings.extend(refs.warnings);
    walk.warnings.extend(query_refs.warnings);
    walk.spec_dirs = refs.dirs.into_iter().chain(query_refs.dirs).collect();
    for (path, role) in refs.files.into_iter().chain(query_refs.files) {
        walk.spec_files.insert(path.clone());
        if walk.files.contains_key(&path) {
            continue;
        }
        // Missing referenced files are diagnosed by the validate step, not
        // reported here.
        if let Some(text) = read_text(&path) {
            walk.files.insert(path, (role, text));
        }
    }

    // The `.env` files that set variables, gitignored or not (ADR 0012).
    let app_dir = manifest_text.is_some().then_some(app_root);
    for path in crate::discover::dotenv_files(app_dir, &configs) {
        if walk.files.contains_key(&path) {
            continue;
        }
        if let Some(text) = crate::discover::read_dotenv(&[app_root], &path) {
            walk.files.insert(path, (FileRole::DotEnv, text));
        }
    }

    // The candidate local modules (ADR 0005): modules outside the app that
    // its code may be compiled from, named by its own go.mod and package.json
    // files, the go.work in effect, and an enclosing npm workspace. Which of
    // them join is decided by the app's imports.
    let manifests: Vec<(String, FileRole, String)> = walk
        .files
        .iter()
        .filter(|(_, (role, _))| {
            matches!(
                role,
                FileRole::GoMod | FileRole::PackageJson | FileRole::PyProject | FileRole::CargoToml
            )
        })
        .map(|(path, (role, text))| (path.to_string_lossy().into_owned(), *role, text.clone()))
        .collect();
    walk.local = local_modules(
        app_root,
        manifests
            .iter()
            .map(|(p, r, t)| (p.as_str(), *r, t.as_str())),
    );
    walk
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;

    #[test]
    fn manifest_edits_only_rewalk_when_discovery_changes() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(app.join("worker/src")).unwrap();
        std::fs::create_dir_all(shared.join("src")).unwrap();
        std::fs::write(shared.join("Cargo.toml"), "[package]\nname='shared'").unwrap();
        std::fs::write(shared.join("src/lib.rs"), "pub fn f() {}").unwrap();
        std::fs::write(app.join("worker/src/main.rs"), "fn main() {}").unwrap();
        std::fs::write(
            app.join("worker/encore.service.json"),
            r#"{"name":"worker","lang":"rust","dev":{"cmd":["true"]}}"#,
        )
        .unwrap();
        let manifest = app.join("worker/Cargo.toml");
        let original = "[package]\nname='worker'\nversion='0.1.0'\n";
        std::fs::write(&manifest, original).unwrap();
        let mut session = ParseSession::seed(app);
        let before = session.output().content_identity();
        let paths = std::slice::from_ref(&manifest);
        let _ = session.watch_filter();
        std::fs::write(&manifest, original.replace("0.1.0", "0.1.1")).unwrap();
        assert!(session.apply_changes(paths));
        assert_ne!(before, session.output().content_identity());
        assert!(!session.apply_changes(paths));
        assert!(session.watch_base.get().is_some());

        let dep = "[dependencies]\nshared={path='../../shared'}";
        std::fs::write(&manifest, format!("{original}{dep}")).unwrap();
        assert!(session.apply_changes(paths));
        assert_eq!(
            session.watch_filter().roots(),
            std::slice::from_ref(&shared)
        );
        assert!(session.files.contains_key(&shared.join("src/lib.rs")));

        std::fs::write(&manifest, original).unwrap();
        assert!(session.apply_changes(paths));
        assert!(session.watch_filter().roots().is_empty());
        assert!(!session.files.contains_key(&shared.join("src/lib.rs")));
        assert_eq!(before, session.output().content_identity());
    }

    #[test]
    fn service_edits_only_rewalk_when_discovery_changes() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("encore.service.json");
        let dotenv = root.path().join(".env");
        let query = root.path().join("user.graphql");
        let original = r#"{"name":"web","lang":"typescript","dev":{"cmd":["node"]}}"#;
        std::fs::write(&config, original).unwrap();
        std::fs::write(root.path().join(".gitignore"), ".env\n").unwrap();
        std::fs::write(&dotenv, "MODE=test\n").unwrap();
        std::fs::write(&query, "query User { name }").unwrap();

        let mut session = ParseSession::seed(root.path().to_owned());
        let before = session.output().content_identity();
        let _ = session.watch_filter();
        let paths = std::slice::from_ref(&config);
        std::fs::write(&config, original.replace("node", "bun")).unwrap();
        assert!(session.apply_changes(paths));
        assert_ne!(session.output().content_identity(), before);
        assert!(!session.apply_changes(paths));
        // A re-walk drops the watch index, even if it finds the same files.
        assert!(session.watch_base.get().is_some());
        assert!(session.files.contains_key(&dotenv));

        // A client and a hosted frontend can each introduce query files.
        for section in [
            r#""clients":[{"service":"users","graphql":"user.graphql"}]"#,
            r#""frontend":{"gateways":[{"gateway":"api","graphql":"user.graphql"}]}"#,
        ] {
            let text = format!(r#"{{"name":"web","lang":"typescript",{section}}}"#);
            std::fs::write(&config, text).unwrap();
            assert!(session.apply_changes(paths));
            assert!(session.files.contains_key(&query), "{section}");
            std::fs::write(&config, original).unwrap();
            assert!(session.apply_changes(paths));
            assert!(!session.files.contains_key(&query));
        }

        // Even a service with no specs stops contributing its dotenv files
        // while its config cannot be parsed.
        std::fs::write(&config, "{").unwrap();
        assert!(session.apply_changes(paths));
        assert!(!session.files.contains_key(&dotenv));
        std::fs::write(&config, original).unwrap();
        assert!(session.apply_changes(paths));
        assert!(session.files.contains_key(&dotenv));
    }

    #[cfg(unix)]
    #[test]
    fn a_service_referenced_as_a_query_still_drops_out_when_symlinked() {
        let root = tempfile::tempdir().unwrap();
        let app = root.path().join("app");
        std::fs::create_dir(&app).unwrap();
        let config = app.join("encore.service.json");
        let outside = root.path().join("outside");
        std::fs::write(
            &config,
            r#"{"name":"web","lang":"typescript","clients":[{"service":"api","graphql":"encore.service.json"}]}"#,
        )
        .unwrap();
        let mut session = ParseSession::seed(app);
        assert!(session.spec_files.contains(&config));
        std::fs::rename(&config, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &config).unwrap();
        assert!(session.apply_changes(&[config]));
        assert!(session.output().metadata.services.is_empty());
    }

    #[test]
    fn go_dependencies_follow_the_first_source_and_import() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        std::fs::write(dir.join("go.mod"), "module example.com/app\n\ngo 1.21\n").unwrap();
        let mut session = ParseSession::seed(dir.to_owned());
        assert!(!session.go_runtime_loaded);

        let file = dir.join("main.go");
        let paths = std::slice::from_ref(&file);
        std::fs::write(&file, "package app\n").unwrap();
        assert!(session.apply_changes(paths));
        assert!(!session.go_runtime_loaded);

        // A text-only edit can add the first import. C needs no Go installation.
        std::fs::write(&file, "package app\nimport \"C\"\n").unwrap();
        assert!(session.apply_changes(paths));
        assert!(session.go_runtime_loaded);
        let packages = |s: &ParseSession| s.go.ws.toolchain(&s.db).packages(&s.db).clone();
        let runtime = packages(&session);
        let seeded = ParseSession::seed(dir.to_owned());
        assert!(seeded.go_runtime_loaded);
        assert_eq!(runtime, packages(&seeded));

        std::fs::remove_file(&file).unwrap();
        assert!(session.apply_changes(paths));
        std::fs::write(&file, "package app\nimport \"C\"\n").unwrap();
        assert!(session.apply_changes(paths));
        assert!(Arc::ptr_eq(&runtime, &packages(&session)));
    }

    #[test]
    fn one_failed_go_listing_does_not_hide_other_modules() {
        if std::process::Command::new("go")
            .arg("version")
            .output()
            .is_err()
        {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let dirs = ["one", "broken", "two"].map(|name| root.path().join(name));
        if crate::discover::find_go_work(root.path()).is_some() {
            // These modules need to be listed independently.
            return;
        }
        for (dir, name) in dirs.iter().zip(["one", "broken", "two"]) {
            std::fs::create_dir(dir).unwrap();
            let text = if name == "broken" {
                "module".to_string()
            } else {
                format!("module example.com/{name}\n\ngo 1.21\n")
            };
            std::fs::write(dir.join("go.mod"), text).unwrap();
        }
        let deps = list_go_deps(&dirs, true);
        assert_eq!(deps.warnings.len(), 1, "{:?}", deps.warnings);
        assert!(deps.warnings[0].contains(&dirs[1].display().to_string()));
        let listing = deps.listing.unwrap();
        let paths: Vec<_> = listing.modules.iter().map(|m| m.path.as_str()).collect();
        assert_eq!(paths, ["example.com/one", "example.com/two"]);
    }

    /// A prefetch whose list takes a moment, and says when it is done.
    fn slow_prefetch(modules: Vec<PathBuf>) -> (DepPrefetch, Arc<AtomicBool>) {
        let done = Arc::new(AtomicBool::new(false));
        let finished = done.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            finished.store(true, Ordering::SeqCst);
            DepListing {
                listing: None,
                kept: BTreeMap::new(),
                warnings: vec!["listed".to_string()],
            }
        });
        let prefetch = DepPrefetch {
            modules,
            handle: Some(handle),
        };
        (prefetch, done)
    }

    #[test]
    fn a_prefetch_dropped_unused_is_waited_for() {
        let (prefetch, done) = slow_prefetch(vec![PathBuf::from("/app")]);
        drop(prefetch);
        assert!(
            done.load(Ordering::SeqCst),
            "the list outlived its prefetch"
        );
    }

    #[test]
    fn a_prefetch_of_other_modules_is_waited_for_and_not_used() {
        let (prefetch, done) = slow_prefetch(vec![PathBuf::from("/app")]);
        let listing = prefetch.listing_of(&[PathBuf::from("/other")]);
        assert!(listing.is_none());
        assert!(
            done.load(Ordering::SeqCst),
            "the list outlived its prefetch"
        );
    }

    #[test]
    fn a_prefetch_of_the_modules_is_their_listing() {
        let (prefetch, _) = slow_prefetch(vec![PathBuf::from("/app")]);
        let listing = prefetch.listing_of(&[PathBuf::from("/app")]).unwrap();
        assert_eq!(listing.warnings, ["listed"]);
    }
}
