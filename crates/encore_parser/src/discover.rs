//! Filesystem discovery of an app's source files.
//!
//! The parser itself is pure — it parses in-memory [`crate::FileInput`]s. This
//! module is the filesystem front door shared by its consumers (the
//! `encore-parse` CLI, the daemon's run pipeline) so they agree on which files
//! on disk make up an app.
//!
//! Discovery is **two-pass**: pass 1 walks the tree collecting the files
//! [`crate::file_role`] classifies by name (sources, `encore.service.json`,
//! `encore.app.json`); pass 2 peeks at the collected configs and follows their
//! *references* — a service's OpenAPI/GraphQL spec files and the `.proto`
//! files under its `protos` dir and the app-level include roots. Following
//! references (rather than ingesting `*.yaml`/`*.proto` by extension) keeps
//! the input set exactly "the files that are part of the app's meaning": a
//! stray YAML in the repo is never read, never watched, and never perturbs
//! positional `file_id` assignment.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;

use crate::ir::ApiEntry;
use crate::{FileInput, FileRole, file_role};

/// The directory of an app (or a service in it) that is Encore's own: its
/// state, what its tests leave behind, and the daemon's overlays
/// ([`crate::queries::Workspace::overlays`]). Never walked.
pub const ENCORE_DIR: &str = ".encore";

/// Directory names never descended into during discovery, with
/// [`ENVIRONMENT_DIRS`]. A Python virtual environment is skipped whatever it
/// is called (see [`is_skipped_dir`]).
pub const SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "dist",
    "build",
    "target",
    ENCORE_DIR,
    "encore.gen",
    // Where the daemon materializes generated service-to-service clients
    // (`encore_gen/clients/...`; under `src/` for Rust services). Never
    // parser input, and skipping it keeps the daemon's own writes from
    // re-triggering parses.
    "encore_gen",
];

/// Directory names of installed packages and of tools' caches: Python's
/// virtual environments as they are usually called, and what its tools keep
/// beside the source. Never source, and they can hold all of a project's
/// dependencies, which a `python -m venv` environment doesn't ignore for
/// itself (Python 3.13's does, as `uv`'s does). Skipped as [`SKIP_DIRS`]
/// are, and not watched either, unlike some of those, which can hold
/// embedded build output.
///
/// Only names nobody gives a package of their own: an environment called
/// anything else (`env`, say) is known by its [`VIRTUALENV_MARKER`].
pub const ENVIRONMENT_DIRS: &[&str] = &[
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".tox",
    ".nox",
];

/// The file at the top of every Python virtual environment (PEP 405),
/// whatever its directory is called.
pub const VIRTUALENV_MARKER: &str = "pyvenv.cfg";

/// Whether `path` is a [`VIRTUALENV_MARKER`]: made or removed, it turns
/// its directory into one discovery skips, or back.
pub fn is_virtualenv_marker(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name == VIRTUALENV_MARKER)
}

/// Whether a directory called `name` is skipped, wherever it is: one of
/// [`SKIP_DIRS`] or [`ENVIRONMENT_DIRS`].
pub fn is_skipped_dir_name(name: &str) -> bool {
    SKIP_DIRS.contains(&name) || ENVIRONMENT_DIRS.contains(&name)
}

/// Whether `dir` is a Python virtual environment: it has a
/// [`VIRTUALENV_MARKER`].
pub fn is_virtualenv(dir: &Path) -> bool {
    dir.join(VIRTUALENV_MARKER).is_file()
}

/// Whether the directory `dir` is one no walk of an app descends into: by
/// its name ([`is_skipped_dir_name`]), or, whatever it is called, as a
/// Python virtual environment.
pub fn is_skipped_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_skipped_dir_name)
        || is_virtualenv(dir)
}

/// Whether `path`, below `root`, is in or is a Python virtual environment:
/// a directory on the way from `root` to it, `root` aside, that has a
/// [`VIRTUALENV_MARKER`]. A path outside `root` is in none.
pub fn in_virtualenv(root: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(root) else {
        return false;
    };
    let mut at = root.to_path_buf();
    rel.components().any(|part| {
        at.push(part);
        is_virtualenv(&at)
    })
}

/// The result of [`discover_files`].
#[derive(Debug, Default)]
pub struct Discovery {
    /// The discovered files, ready to feed to [`crate::parse_app`], sorted by
    /// path so that positional `file_id` assignment (see
    /// [`crate::build_workspace`]) is stable across runs.
    pub files: Vec<FileInput>,
    /// Human-readable notes about paths that were skipped because they could
    /// not be read; discovery continues past them.
    pub warnings: Vec<String>,
}

/// Recursively collect the parseable files under each of `roots` (or a root
/// itself, when it is a file) — TypeScript, Go, `encore.service.json`, and
/// `encore.app.json` — each tagged with its [`FileRole`], skipping [`is_skipped_dir`]s;
/// then follow the collected configs' references to their spec files (pass 2).
/// Unreadable files and directories are recorded as warnings rather than
/// aborting discovery.
pub fn discover_files(roots: &[PathBuf]) -> Discovery {
    let mut discovery = Discovery::default();
    for root in roots {
        collect(root, root, &mut discovery);
    }

    // Pass 2: follow config references to spec files. Include roots resolve
    // against the directory holding `encore.app.json` (when one was collected).
    let manifest = discovery
        .files
        .iter()
        .find(|f| f.role == FileRole::AppManifest)
        .map(|f| (f.path.clone(), f.text.clone()));
    let configs: Vec<(String, String)> = discovery
        .files
        .iter()
        .filter(|f| f.role == FileRole::EncoreService)
        .map(|f| (f.path.clone(), f.text.clone()))
        .collect();
    let refs = referenced_spec_files(
        manifest
            .as_ref()
            .map(|(path, text)| (manifest_root(path), text.as_str())),
        &configs,
    );
    let suite_configs: Vec<(String, String)> = discovery
        .files
        .iter()
        .filter(|f| f.role == FileRole::EncoreSystest)
        .map(|f| (f.path.clone(), f.text.clone()))
        .collect();
    let frontend_configs: Vec<(String, String)> = discovery
        .files
        .iter()
        .filter(|f| f.role == FileRole::EncoreFrontend)
        .map(|f| (f.path.clone(), f.text.clone()))
        .collect();
    let query_refs = referenced_query_files(&suite_configs, &frontend_configs);
    discovery.warnings.extend(refs.warnings);
    discovery.warnings.extend(query_refs.warnings);
    let existing: BTreeSet<String> = discovery.files.iter().map(|f| f.path.clone()).collect();
    for (path, role) in refs.files.into_iter().chain(query_refs.files) {
        let path_str = path.to_string_lossy().into_owned();
        if existing.contains(&path_str) {
            continue;
        }
        // A missing referenced file is not a discovery warning: the validate
        // step diagnoses it properly, anchored to the config that names it.
        if let Ok(text) = std::fs::read_to_string(&path) {
            discovery.files.push(FileInput::new(path_str, text, role));
        }
    }

    // Pass 3: the `.env` files that set variables, gitignored or not.
    let mut existing: BTreeSet<String> = discovery.files.iter().map(|f| f.path.clone()).collect();
    for path in dotenv_files(
        manifest.as_ref().map(|(path, _)| manifest_root(path)),
        &configs,
    ) {
        let path_str = path.to_string_lossy().into_owned();
        if !existing.insert(path_str.clone()) {
            continue;
        }
        let roots: Vec<&Path> = roots.iter().map(PathBuf::as_path).collect();
        if let Some(text) = read_dotenv(&roots, &path) {
            discovery.files.push(FileInput::dotenv(path_str, text));
        }
    }

    discovery.files.sort_by(|a, b| a.path.cmp(&b.path));
    discovery
}

/// The `.env` files that set the app's variables, whether or not they exist
/// (ADR 0012): those in the app root (the directory of `encore.app.json`), and
/// in each service's root, as `configs` declare them. Read even when the
/// ignore rules exclude them: `.env.local` is gitignored by design, as a
/// config's user override is.
pub(crate) fn dotenv_files(app_root: Option<&Path>, configs: &[(String, String)]) -> Vec<PathBuf> {
    let mut dirs: BTreeSet<PathBuf> = app_root.map(Path::to_path_buf).into_iter().collect();
    for (path, text) in configs {
        if let Ok(svc) = crate::service::parse_config(text, path)
            && !svc.root_dir.is_empty()
        {
            dirs.insert(PathBuf::from(svc.root_dir));
        }
    }
    dirs.iter()
        .flat_map(|dir| crate::dotenv::FILES.iter().map(move |name| dir.join(name)))
        .collect()
}

/// The text of the `.env` file at `path`, if it is one a walk from one of
/// `roots` finds: a regular file reached through no symlink, as every file
/// the parser reads is ([`crate::session::walked_to`]). A `.env` that is a
/// symlink, or lies behind one, sets nothing, so no file outside the app's
/// tree ends up in its metadata (ADR 0012).
pub(crate) fn read_dotenv(roots: &[&Path], path: &Path) -> Option<String> {
    roots
        .iter()
        .any(|root| crate::session::walked_to(root, path))
        .then(|| std::fs::read_to_string(path).ok())
        .flatten()
}

/// The directory containing an `encore.app.json` file — the base its include roots
/// resolve against.
fn manifest_root(manifest_path: &str) -> &Path {
    Path::new(manifest_path).parent().unwrap_or(Path::new(""))
}

/// The spec files referenced by an app's configs.
///
/// Shared by [`discover_files`] and the session walker so both agree on what
/// pass 2 ingests. Purely reference resolution plus directory listing: the
/// caller reads the files (and decides how to report missing ones).
pub(crate) struct SpecRefs {
    /// Referenced spec files, tagged with the role they'd be ingested under.
    /// A referenced file may not exist on disk — the validate step owns that
    /// diagnostic; callers skip what they cannot read.
    pub files: Vec<(PathBuf, FileRole)>,
    /// Referenced directories (proto dirs and app include roots). Watch these:
    /// a `.proto` appearing in one changes the referenced file set without any
    /// config edit.
    pub dirs: Vec<PathBuf>,
    /// Notes about referenced directories that could not be listed.
    pub warnings: Vec<String>,
}

/// Resolves the spec files referenced by the given service configs (and the
/// app manifest's include roots): each OpenAPI/GraphQL entry's file, and every
/// `.proto` under each gRPC entry's `protos` dir and each include root.
///
/// Configs that fail to parse contribute nothing here — the salsa `service`
/// query owns config diagnostics, and an unparseable config produces no
/// service (so no spec queries would consume the files anyway).
pub(crate) fn referenced_spec_files(
    manifest: Option<(&Path, &str)>,
    configs: &[(String, String)],
) -> SpecRefs {
    // BTreeMap for deterministic output order; first insertion wins so a file
    // referenced twice keeps one role.
    let mut files: BTreeMap<PathBuf, FileRole> = BTreeMap::new();
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut warnings = Vec::new();

    for (path, text) in configs {
        let Ok(svc) = crate::service::parse_config(text, path) else {
            continue;
        };
        let base = PathBuf::from(&svc.root_dir);
        for entry in &svc.api {
            match entry {
                ApiEntry::OpenApi(e) => {
                    files
                        .entry(resolve_spec_path(&base, &e.spec))
                        .or_insert(FileRole::OpenApiSpec);
                }
                ApiEntry::GraphQl(e) => {
                    files
                        .entry(resolve_spec_path(&base, &e.schema))
                        .or_insert(FileRole::GraphQlSchema);
                }
                // A passthrough declares no document, so there is nothing to
                // discover: the service serves whatever it likes under the
                // prefix.
                ApiEntry::Http(_) => {}
                // The framework's endpoints are in the service's Go sources,
                // which are discovered as such.
                ApiEntry::Encore(_) => {}
                ApiEntry::Grpc(e) => {
                    dirs.insert(resolve_spec_path(&base, &e.protos));
                }
            }
        }
        for gql in svc.client_graphql.values() {
            let pats = gql.all_patterns();
            crate::graphql_queries::discover_patterns(
                &base,
                &pats,
                &mut files,
                &mut dirs,
                &mut warnings,
            );
        }
        if let Some(fe) = &svc.frontend {
            for gql in fe.gateway_graphql.values() {
                let pats = gql.all_patterns();
                crate::graphql_queries::discover_patterns(
                    &base,
                    &pats,
                    &mut files,
                    &mut dirs,
                    &mut warnings,
                );
            }
        }
    }

    if let Some((app_root, text)) = manifest
        && let Ok(m) = encore_lib::manifest::AppManifest::parse(text)
    {
        for root in &m.api.protos {
            dirs.insert(resolve_spec_path(app_root, root));
        }
    }

    for dir in &dirs {
        collect_protos(dir, &mut files, &mut warnings);
    }

    SpecRefs {
        files: files.into_iter().collect(),
        dirs: dirs.into_iter().collect(),
        warnings,
    }
}

/// Resolves GraphQL query files/globs referenced by `encore.systest.json` and
/// `encore.frontend.json` configs.
pub(crate) fn referenced_query_files(
    suite_configs: &[(String, String)],
    frontend_configs: &[(String, String)],
) -> SpecRefs {
    let mut files: BTreeMap<PathBuf, FileRole> = BTreeMap::new();
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut warnings = Vec::new();

    for (path, text) in suite_configs {
        let Ok(suite) = crate::suite::parse_config(text, path, &[]) else {
            // Even when lang is inferred from project files (so parse_config with
            // empty project_langs fails), extract clients/gateways GraphQL paths
            // directly from the raw JSON.
            let base = Path::new(path)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            if let Ok(serde_json::Value::Object(mut obj)) = serde_json::from_str(text) {
                if let Some(v) = obj.remove("clients")
                    && let Ok((_, gql_map)) =
                        crate::graphql_queries::parse_client_list(v, "\"clients\"", None)
                {
                    for gql in gql_map.values() {
                        let pats = gql.all_patterns();
                        crate::graphql_queries::discover_patterns(
                            &base,
                            &pats,
                            &mut files,
                            &mut dirs,
                            &mut warnings,
                        );
                    }
                }
                if let Some(v) = obj.remove("gateways")
                    && let Ok((_, gql_map)) =
                        crate::graphql_queries::parse_gateway_list(v, "\"gateways\"", true)
                {
                    for gql in gql_map.values() {
                        let pats = gql.all_patterns();
                        crate::graphql_queries::discover_patterns(
                            &base,
                            &pats,
                            &mut files,
                            &mut dirs,
                            &mut warnings,
                        );
                    }
                }
            }
            continue;
        };
        let base = PathBuf::from(&suite.root_dir);
        for gql in suite.client_graphql.values() {
            let pats = gql.all_patterns();
            crate::graphql_queries::discover_patterns(
                &base,
                &pats,
                &mut files,
                &mut dirs,
                &mut warnings,
            );
        }
        for gql in suite.gateway_graphql.values() {
            let pats = gql.all_patterns();
            crate::graphql_queries::discover_patterns(
                &base,
                &pats,
                &mut files,
                &mut dirs,
                &mut warnings,
            );
        }
    }

    for (path, text) in frontend_configs {
        let Ok(fe) = crate::frontend::parse_config(text, path) else {
            continue;
        };
        let base = PathBuf::from(&fe.root_dir);
        for gql in fe.gateway_graphql.values() {
            let pats = gql.all_patterns();
            crate::graphql_queries::discover_patterns(
                &base,
                &pats,
                &mut files,
                &mut dirs,
                &mut warnings,
            );
        }
    }

    SpecRefs {
        files: files.into_iter().collect(),
        dirs: dirs.into_iter().collect(),
        warnings,
    }
}

/// Joins a config-referenced relative path onto its base directory and
/// normalizes away `.` components, so the same file referenced as
/// `./openapi.yaml` and `openapi.yaml` resolves to one path. The single
/// place pass-2 paths are built — the spec queries resolve entry references
/// against workspace paths through this same function.
pub(crate) fn resolve_spec_path(base: &Path, rel: &str) -> PathBuf {
    base.join(rel).components().collect()
}

/// Recursively collects the `.proto` files under `dir` (skipping
/// [`is_skipped_dir`]s). A missing dir is silently skipped (validate diagnoses it);
/// other listing errors become warnings.
fn collect_protos(dir: &Path, files: &mut BTreeMap<PathBuf, FileRole>, warnings: &mut Vec<String>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            warnings.push(format!("skipping {}: {e}", dir.display()));
            return;
        }
    };
    for entry in entries.flatten() {
        let child = entry.path();
        match entry.file_type() {
            Ok(ft) if ft.is_dir() && !is_skipped_dir(&child) => {
                collect_protos(&child, files, warnings)
            }
            Ok(ft)
                if ft.is_file() && child.extension().and_then(|e| e.to_str()) == Some("proto") =>
            {
                files
                    .entry(child.components().collect())
                    .or_insert(FileRole::Proto);
            }
            _ => {}
        }
    }
}

/// A module outside the app that the app's code may be compiled from (ADR
/// 0005) — a Go module the app `replace`s with a local directory or a
/// `go.work` uses, or an npm package the app depends on by path (`file:`,
/// `link:`) or that its enclosing monorepo's workspaces declare. Its files of
/// `roles` join the app's once the app imports `path` — only its sources and
/// module files, never Encore configs, since services live in the app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalModule {
    pub kind: LocalModuleKind,
    /// What the app's imports are matched against: the module path (Go), the
    /// package name (npm), or the top-level packages the directory holds
    /// (Python, whose distribution name need not be its import name).
    pub names: Vec<String>,
    pub dir: PathBuf,
    pub roles: &'static [FileRole],
}

impl LocalModule {
    /// Whether a file of `role` at `path` is one the module contributes to
    /// the app: under its directory, of a role it has, and — for a Cargo
    /// package — part of what a dependent is compiled from. A package's
    /// `examples`, `tests` and `benches` are targets of its own, built only
    /// for itself, so what they declare is not the app's.
    pub fn contributes(&self, path: &Path, role: FileRole) -> bool {
        let Ok(within) = path.strip_prefix(&self.dir) else {
            return false;
        };
        if !self.roles.contains(&role) {
            return false;
        }
        if self.kind != LocalModuleKind::Cargo {
            return true;
        }
        let own_target = within
            .components()
            .next()
            .and_then(|first| first.as_os_str().to_str())
            .is_some_and(|first| matches!(first, "examples" | "tests" | "benches"));
        !own_target
    }
}

/// Which ecosystem a [`LocalModule`] belongs to, and so which imports can
/// reach it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalModuleKind {
    Go,
    Npm,
    Python,
    /// A Cargo path dependency: declared, so always compiled in — there is no
    /// import to wait for.
    Cargo,
}

/// The local modules an app may be compiled from, and the files deciding them
/// that are not parser input (see [`local_modules`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LocalModules {
    /// Sorted by directory, one per directory.
    pub modules: Vec<LocalModule>,
    /// The files outside the parser's input that decide the modules: the
    /// `go.work` in effect (or, when there is none, where the app's own would
    /// go, so that creating one is noticed) and an enclosing npm workspace's
    /// root manifest. Watch these: an edit changes which modules there are.
    pub manifests: Vec<PathBuf>,
}

/// The file roles a Go local module contributes.
const GO_MODULE_ROLES: &[FileRole] = &[FileRole::Go, FileRole::GoMod];

/// The file roles an npm local package contributes.
const NPM_MODULE_ROLES: &[FileRole] = &[
    FileRole::TypeScript,
    FileRole::PackageJson,
    FileRole::TsConfig,
];

/// The file roles a Cargo local package contributes.
const CARGO_MODULE_ROLES: &[FileRole] = &[FileRole::Rust, FileRole::CargoToml];

/// The file roles a Python local package contributes.
const PY_MODULE_ROLES: &[FileRole] = &[FileRole::Python, FileRole::PyProject];

/// The `package.json` fields listing dependencies.
const NPM_DEPENDENCY_FIELDS: &[&str] = &[
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
];

/// The modules outside `app_root` that the app's code may be compiled from,
/// given the app's own module manifests (`(path, role, contents)` for its
/// `go.mod`s and `package.json`s):
///
/// - the directory target of every `replace` in the app's `go.mod`s, and every
///   module (and directory `replace`) of the `go.work` in effect;
/// - every `file:`/`link:` dependency of the app's `package.json`s, and every
///   package of an enclosing npm workspace (`workspaces`, or
///   `pnpm-workspace.yaml`).
///
/// Only the app's own manifests count — Go ignores the `replace` directives of
/// a dependency's `go.mod` — so a local module never adds more. Candidates
/// only: which of them the app compiles from depends on its imports, which the
/// session follows.
///
/// Encore's own SDKs are never the app's (see [`is_encore_sdk`]).
pub(crate) fn local_modules<'a>(
    app_root: &Path,
    manifests: impl IntoIterator<Item = (&'a str, FileRole, &'a str)>,
) -> LocalModules {
    let app_root = normalize(app_root);
    let mut dirs: BTreeMap<PathBuf, (LocalModuleKind, Vec<String>)> = BTreeMap::new();
    let mut add = |kind: LocalModuleKind, module: String, dir: PathBuf| {
        if !is_encore_sdk(kind, &module) && !dir.starts_with(&app_root) {
            dirs.entry(dir).or_insert((kind, vec![module]));
        }
    };
    let add_python =
        |dir: PathBuf, dirs: &mut BTreeMap<PathBuf, (LocalModuleKind, Vec<String>)>| {
            let names = python_packages_in(&dir);
            let encores = names
                .iter()
                .any(|name| is_encore_sdk(LocalModuleKind::Python, name));
            if !encores && !dir.starts_with(&app_root) && !names.is_empty() {
                dirs.entry(dir).or_insert((LocalModuleKind::Python, names));
            }
        };
    let mut python_dirs: Vec<PathBuf> = Vec::new();
    let mut cargo_manifests: Vec<PathBuf> = Vec::new();

    for (path, role, text) in manifests {
        let base = Path::new(path).parent().unwrap_or(Path::new(""));
        match role {
            FileRole::GoMod => {
                for (module, target) in encore_lib::gomod::local_replacements(text) {
                    add(LocalModuleKind::Go, module, normalize(&base.join(target)));
                }
            }
            FileRole::PackageJson => {
                let Some(json) = npm_manifest(text) else {
                    continue;
                };
                for (name, target) in npm_path_dependencies(&json) {
                    add(LocalModuleKind::Npm, name, normalize(&base.join(target)));
                }
            }
            FileRole::PyProject => {
                let Ok(toml) = text.parse::<toml::Table>() else {
                    continue;
                };
                for target in python_path_dependencies(&toml) {
                    python_dirs.push(normalize(&base.join(target)));
                }
            }
            FileRole::CargoToml => {
                for (name, dir) in cargo_path_dependencies(base, text, &mut cargo_manifests) {
                    add(LocalModuleKind::Cargo, name, dir);
                }
            }
            _ => {}
        }
    }

    let mut watched = cargo_manifests;
    let work = find_go_work(&app_root);
    if let Some(text) = work.as_ref().and_then(|w| std::fs::read_to_string(w).ok()) {
        let base = work
            .as_deref()
            .and_then(Path::parent)
            .unwrap_or(Path::new(""));
        for dir in encore_lib::gomod::work_uses(&text) {
            let dir = normalize(&base.join(dir));
            // A used directory is known by the module its go.mod declares.
            let module = std::fs::read_to_string(dir.join("go.mod"))
                .ok()
                .and_then(|go_mod| crate::go_workspace::parse_module_path(&go_mod));
            if let Some(module) = module {
                add(LocalModuleKind::Go, module, dir);
            }
        }
        for (module, target) in encore_lib::gomod::local_replacements(&text) {
            add(LocalModuleKind::Go, module, normalize(&base.join(target)));
        }
    }
    watched.push(work.unwrap_or_else(|| app_root.join("go.work")));

    if let Some(workspace) = npm_workspace(&app_root) {
        for dir in workspace.members {
            let name = std::fs::read_to_string(dir.join("package.json"))
                .ok()
                .and_then(|text| {
                    crate::ts_workspace::parse_package(&dir.join("package.json"), &text)
                })
                .map(|pkg| pkg.name);
            if let Some(name) = name {
                add(LocalModuleKind::Npm, name, dir);
            }
        }
        watched.push(workspace.manifest);
    }

    if let Some(workspace) = uv_workspace(&app_root) {
        python_dirs.extend(workspace.members);
        watched.push(workspace.manifest);
    }
    for dir in python_dirs {
        add_python(dir, &mut dirs);
    }

    LocalModules {
        modules: dirs
            .into_iter()
            .map(|(dir, (kind, names))| LocalModule {
                kind,
                names,
                dir,
                roles: match kind {
                    LocalModuleKind::Go => GO_MODULE_ROLES,
                    LocalModuleKind::Npm => NPM_MODULE_ROLES,
                    LocalModuleKind::Python => PY_MODULE_ROLES,
                    LocalModuleKind::Cargo => CARGO_MODULE_ROLES,
                },
            })
            .collect(),
        manifests: watched,
    }
}

/// Can an edit to an existing app manifest leave the local module candidates
/// alone? Compare the same path dependencies as `local_modules`. A manifest
/// can also start declaring a workspace, even if it wasn't watched as one yet.
pub(crate) fn same_module_discovery(role: FileRole, before: &str, after: &str) -> bool {
    if before == after {
        return true;
    }
    match role {
        FileRole::PackageJson => {
            let (Some(a), Some(b)) = (npm_manifest(before), npm_manifest(after)) else {
                return false;
            };
            a.get("workspaces") == b.get("workspaces")
                && npm_path_dependencies(&a) == npm_path_dependencies(&b)
        }
        FileRole::PyProject | FileRole::CargoToml => {
            let (Ok(a), Ok(b)) = (before.parse::<toml::Table>(), after.parse::<toml::Table>())
            else {
                return false;
            };
            if role == FileRole::PyProject {
                uv_workspace_table(&a) == uv_workspace_table(&b)
                    && python_path_dependencies(&a) == python_path_dependencies(&b)
            } else {
                a.get("workspace") == b.get("workspace")
                    && cargo_local_dependencies(&a).eq(cargo_local_dependencies(&b))
            }
        }
        _ => false,
    }
}

/// A direct path or, for a dependency inherited from the workspace, no
/// path until we consult the enclosing manifest.
fn cargo_local_dependencies(toml: &toml::Table) -> impl Iterator<Item = (&str, Option<&str>)> {
    ["dependencies", "dev-dependencies", "build-dependencies"]
        .into_iter()
        .filter_map(|field| toml.get(field)?.as_table())
        .flatten()
        .filter_map(|(name, spec)| {
            let path = spec.get("path").and_then(|p| p.as_str());
            let inherited = spec.get("workspace").and_then(|w| w.as_bool()) == Some(true);
            (path.is_some() || inherited).then_some((name.as_str(), path))
        })
}

/// A `Cargo.toml`'s dependencies on local packages: `(crate name, directory)`
/// for each `path` dependency, and each `workspace = true` one the enclosing
/// workspace's `[workspace.dependencies]` gives a path — whose manifest joins
/// `manifests`, since it decides the directory.
fn cargo_path_dependencies(
    base: &Path,
    text: &str,
    manifests: &mut Vec<PathBuf>,
) -> Vec<(String, PathBuf)> {
    let Ok(toml) = text.parse::<toml::Table>() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut workspace: Option<(PathBuf, toml::Table)> = None;
    for (name, path) in cargo_local_dependencies(&toml) {
        if let Some(path) = path {
            out.push((name.to_owned(), normalize(&base.join(path))));
            continue;
        }
        if workspace.is_none() {
            workspace = base.ancestors().skip(1).find_map(|dir| {
                let manifest = dir.join("Cargo.toml");
                let text = std::fs::read_to_string(&manifest).ok()?;
                let table = text.parse::<toml::Table>().ok()?;
                table.contains_key("workspace").then(|| {
                    manifests.push(manifest);
                    (dir.to_path_buf(), table)
                })
            });
        }
        let path = workspace.as_ref().and_then(|(dir, table)| {
            let path = table
                .get("workspace")?
                .get("dependencies")?
                .get(name)?
                .get("path")?
                .as_str()?;
            Some(normalize(&dir.join(path)))
        });
        if let Some(path) = path {
            out.push((name.to_owned(), path));
        }
    }
    out
}

/// A `pyproject.toml`'s dependencies on a local directory, as written: uv's
/// `[tool.uv.sources] name = { path = "…" }` and Poetry's
/// `[tool.poetry.dependencies] name = { path = "…" }` (dev groups included).
fn python_path_dependencies(toml: &toml::Table) -> Vec<String> {
    let tool = toml.get("tool").and_then(|t| t.as_table());
    let mut tables: Vec<&toml::Table> = Vec::new();
    if let Some(sources) = tool
        .and_then(|t| t.get("uv"))
        .and_then(|u| u.get("sources"))
        .and_then(|s| s.as_table())
    {
        tables.push(sources);
    }
    if let Some(poetry) = tool
        .and_then(|t| t.get("poetry"))
        .and_then(|p| p.as_table())
    {
        if let Some(deps) = poetry.get("dependencies").and_then(|d| d.as_table()) {
            tables.push(deps);
        }
        if let Some(groups) = poetry.get("group").and_then(|g| g.as_table()) {
            for group in groups.values() {
                if let Some(deps) = group.get("dependencies").and_then(|d| d.as_table()) {
                    tables.push(deps);
                }
            }
        }
    }
    tables
        .into_iter()
        .flat_map(|table| table.values())
        .filter_map(|spec| {
            spec.get("path")
                .and_then(|p| p.as_str())
                .map(str::to_string)
        })
        .collect()
}

/// The top-level Python packages (and single-file modules) a project
/// directory holds, directly or under a `src/` layout: what importing it names.
fn python_packages_in(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for base in [dir.join("src"), dir.to_path_buf()] {
        let Ok(entries) = std::fs::read_dir(&base) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if path.join("__init__.py").is_file() {
                names.push(name);
            } else if let Some(stem) = name.strip_suffix(".py")
                && !matches!(stem, "setup" | "conftest" | "noxfile")
            {
                names.push(stem.to_string());
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

fn uv_workspace_table(toml: &toml::Table) -> Option<&toml::Value> {
    toml.get("tool")
        .and_then(|t| t.get("uv"))
        .and_then(|u| u.get("workspace"))
}

/// A uv workspace enclosing an app: the nearest `pyproject.toml` at or above
/// the app root declaring `[tool.uv.workspace]`, and its members' directories.
fn uv_workspace(app_root: &Path) -> Option<NpmWorkspace> {
    for dir in app_root.ancestors() {
        let manifest = dir.join("pyproject.toml");
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        let Ok(toml) = text.parse::<toml::Table>() else {
            continue;
        };
        let Some(workspace) = uv_workspace_table(&toml) else {
            continue;
        };
        let patterns: Vec<String> = workspace
            .get("members")
            .and_then(|m| m.as_array())
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        return Some(NpmWorkspace {
            manifest,
            members: expand_members(dir, &patterns, "pyproject.toml"),
        });
    }
    None
}

/// Whether the local module `name` (of `kind`, named as [`LocalModule`]'s
/// `names` are) is one of Encore's SDKs. A checkout's or a bundle's build
/// points the app's manifests at the SDKs' local sources (the CLI's
/// `sdk_deps`), but their code is still not the app's: its environment
/// variable reads, say, are the SDK's, not ones the app makes. What the parser
/// needs of the Go modules comes from the installation
/// (`golist_facts::runtime_modules`).
fn is_encore_sdk(kind: LocalModuleKind, name: &str) -> bool {
    match kind {
        LocalModuleKind::Go => crate::go_workspace::golist_facts::in_runtime_module(name),
        LocalModuleKind::Npm => matches!(name, "@encore.dev/sdk" | "@encore.dev/framework"),
        // Named by its top-level package, which `encore-dev` installs.
        LocalModuleKind::Python => name == "encore",
        LocalModuleKind::Cargo => name == "encore-dev",
    }
}

fn npm_manifest(text: &str) -> Option<serde_json::Value> {
    serde_json::from_str(&encore_lib::manifest::hujson::standardize(text)).ok()
}

/// A `package.json`'s dependencies on a local directory: `(name, path)` for
/// every `file:` or `link:` specifier, the path as written.
fn npm_path_dependencies(json: &serde_json::Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for field in NPM_DEPENDENCY_FIELDS {
        let Some(deps) = json.get(field).and_then(|d| d.as_object()) else {
            continue;
        };
        for (name, spec) in deps {
            let target = spec
                .as_str()
                .and_then(|s| s.strip_prefix("file:").or_else(|| s.strip_prefix("link:")));
            if let Some(target) = target {
                out.push((name.clone(), target.to_string()));
            }
        }
    }
    out
}

/// A workspace enclosing an app (npm, or uv for Python): its root manifest,
/// and the package directories its member patterns match.
struct NpmWorkspace {
    manifest: PathBuf,
    members: Vec<PathBuf>,
}

/// The npm workspace `app_root` sits in: the nearest directory at or above it
/// whose `package.json` declares `workspaces`, or that has a
/// `pnpm-workspace.yaml`.
fn npm_workspace(app_root: &Path) -> Option<NpmWorkspace> {
    for dir in app_root.ancestors() {
        let pnpm = dir.join("pnpm-workspace.yaml");
        if let Ok(text) = std::fs::read_to_string(&pnpm) {
            let yaml: serde_json::Value = serde_yaml_ng::from_str(&text).ok()?;
            let patterns = string_list(yaml.get("packages"));
            return Some(NpmWorkspace {
                manifest: pnpm,
                members: expand_members(dir, &patterns, "package.json"),
            });
        }
        let manifest = dir.join("package.json");
        let Ok(text) = std::fs::read_to_string(&manifest) else {
            continue;
        };
        let Some(json) = npm_manifest(&text) else {
            continue;
        };
        // `workspaces: [...]`, or Yarn's `workspaces: { packages: [...] }`.
        let workspaces = json.get("workspaces");
        let patterns = match workspaces {
            Some(serde_json::Value::Object(map)) => string_list(map.get("packages")),
            other => string_list(other),
        };
        if workspaces.is_some() {
            return Some(NpmWorkspace {
                manifest,
                members: expand_members(dir, &patterns, "package.json"),
            });
        }
    }
    None
}

fn string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// The directories under `root` matching workspace member patterns (`*` within
/// a segment, `**` across segments; `!`-prefixed exclusions skipped) that hold
/// a `marker` file (`package.json`, `pyproject.toml`).
fn expand_members(root: &Path, patterns: &[String], marker: &str) -> Vec<PathBuf> {
    fn matches_segment(pattern: &str, name: &str) -> bool {
        let parts: Vec<&str> = pattern.split('*').collect();
        if parts.len() == 1 {
            return pattern == name;
        }
        let mut rest = name;
        for (i, part) in parts.iter().enumerate() {
            if i == 0 {
                let Some(r) = rest.strip_prefix(part) else {
                    return false;
                };
                rest = r;
            } else if i == parts.len() - 1 {
                return rest.ends_with(part);
            } else {
                let Some(idx) = rest.find(part) else {
                    return false;
                };
                rest = &rest[idx + part.len()..];
            }
        }
        true
    }
    fn subdirs(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .filter(|p| !is_skipped_dir(p))
            .collect()
    }
    fn expand(dir: &Path, segments: &[&str], marker: &str, depth: u32, out: &mut Vec<PathBuf>) {
        let Some((first, rest)) = segments.split_first() else {
            if dir.join(marker).is_file() {
                out.push(dir.to_path_buf());
            }
            return;
        };
        match *first {
            "" | "." => expand(dir, rest, marker, depth, out),
            "**" => {
                expand(dir, rest, marker, depth, out);
                if depth < 8 {
                    for sub in subdirs(dir) {
                        expand(&sub, segments, marker, depth + 1, out);
                    }
                }
            }
            seg if seg.contains('*') => {
                for sub in subdirs(dir) {
                    let name = sub.file_name().map(|n| n.to_string_lossy().into_owned());
                    if name.is_some_and(|n| matches_segment(seg, &n)) {
                        expand(&sub, rest, marker, depth, out);
                    }
                }
            }
            seg => expand(&dir.join(seg), rest, marker, depth, out),
        }
    }
    let mut out = Vec::new();
    for pattern in patterns.iter().filter(|p| !p.starts_with('!')) {
        let segments: Vec<&str> = pattern.trim_end_matches('/').split('/').collect();
        expand(root, &segments, marker, 0, &mut out);
    }
    out.sort();
    out.dedup();
    out.into_iter().map(|d| normalize(&d)).collect()
}

/// The `go.work` the Go toolchain would use for a module at `dir`: `GOWORK`
/// when set (`off` meaning none), else the nearest `go.work` in `dir` or any
/// directory above it — Go's own search.
pub(crate) fn find_go_work(dir: &Path) -> Option<PathBuf> {
    encore_lib::gomod::find_go_work(dir, std::env::var_os("GOWORK").as_deref())
}

pub(crate) use encore_lib::paths::normalize;

fn collect(root: &Path, path: &Path, discovery: &mut Discovery) {
    if path.is_file() {
        if let Some(role) = file_role(path) {
            read_file(path, role, discovery);
        }
        return;
    }

    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) => {
            discovery
                .warnings
                .push(format!("skipping {}: {e}", path.display()));
            return;
        }
    };

    for entry in entries.flatten() {
        let child = entry.path();
        match entry.file_type() {
            Ok(ft) if ft.is_dir() && !is_skipped_dir(&child) => collect(root, &child, discovery),
            Ok(ft) if ft.is_file() => {
                if let Some(role) = crate::app_file_role(root, &child) {
                    read_file(&child, role, discovery);
                }
            }
            _ => {}
        }
    }
}

fn read_file(path: &Path, role: FileRole, discovery: &mut Discovery) {
    match std::fs::read_to_string(path) {
        Ok(text) => discovery.files.push(FileInput::new(
            path.to_string_lossy().into_owned(),
            text,
            role,
        )),
        Err(e) => discovery
            .warnings
            .push(format!("skipping {}: {e}", path.display())),
    }
}

/// The `ignore`-crate walker every whole-app walk is built on.
///
/// One configuration, so no two walks disagree about which directories are part
/// of an app: [`is_skipped_dir`]s pruned, `.gitignore`/`.encoreignore` honored (same
/// syntax, and outside a git repo too). Dotfiles are not skipped wholesale —
/// those ignore files have to be read.
pub fn app_walker(app_root: &Path) -> WalkBuilder {
    let mut builder = WalkBuilder::new(app_root);
    builder
        .hidden(false)
        // Scope to the app: don't read ignore files in parent directories.
        .parents(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(false)
        // Honor `.gitignore` even when the app isn't inside a git repo.
        .require_git(false)
        // We don't use generic `.ignore` files.
        .ignore(false)
        .add_custom_ignore_filename(".encoreignore")
        .filter_entry(|entry| {
            // Prune the always-skipped directories (node_modules, .git,
            // virtual environments, …).
            if entry.file_type().is_some_and(|t| t.is_dir()) {
                return !is_skipped_dir(entry.path());
            }
            true
        });
    builder
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes `contents` at `root/rel`, creating parent dirs.
    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn manifest_discovery_tracks_paths_and_workspace_declarations() {
        use FileRole::{CargoToml, PackageJson, PyProject};

        for (role, before, after) in [
            (
                PackageJson,
                r#"{"dependencies":{"lib":"1"}}"#,
                r#"{"dependencies":{"lib":"2"}}"#,
            ),
            (
                PyProject,
                "[project]\nversion='1'",
                "[project]\nversion='2'",
            ),
            (
                CargoToml,
                "[dependencies]\nlib='1'",
                "[dependencies]\nlib='2'",
            ),
        ] {
            assert!(same_module_discovery(role, before, after));
            assert!(!same_module_discovery(role, before, "{"));
        }
        for (role, before, after) in [
            (PackageJson, "{}", r#"{"workspaces":["../*"]}"#),
            (
                PackageJson,
                r#"{"devDependencies":{"lib":"file:../a"}}"#,
                r#"{"devDependencies":{"lib":"link:../b"}}"#,
            ),
            (PyProject, "", "[tool.uv.workspace]"),
            (PyProject, "", "[tool.uv.sources]\nlib={path='../a'}"),
            (
                PyProject,
                "",
                "[tool.poetry.group.dev.dependencies]\nlib={path='../a'}",
            ),
            (CargoToml, "", "[workspace]"),
            (CargoToml, "", "[dev-dependencies]\nlib={workspace=true}"),
            (CargoToml, "", "[build-dependencies]\nlib={path='../a'}"),
        ] {
            assert!(!same_module_discovery(role, before, after), "{after}");
            assert!(!same_module_discovery(role, after, before), "{after}");
        }
    }

    #[test]
    fn follows_config_references() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "encore.app.json",
            r#"{"id": "app", "api": {"protos": ["shared"]}}"#,
        );
        write(
            root,
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "./openapi.yaml"}, {"type": "graphql", "schema": "schema.graphql"}, {"type": "grpc", "protos": "proto"}]} }"#,
        );
        write(root, "users/openapi.yaml", "openapi: 3.0.0");
        write(root, "users/schema.graphql", "type Query { ok: Boolean }");
        write(root, "users/proto/users.proto", "syntax = \"proto3\";");
        write(
            root,
            "users/proto/nested/common.proto",
            "syntax = \"proto3\";",
        );
        write(root, "shared/types.proto", "syntax = \"proto3\";");
        // Not referenced: never ingested, despite the spec-like extensions.
        write(root, "users/notes.yaml", "just: notes");
        write(root, "stray.proto", "syntax = \"proto3\";");
        // An Encore v1 app's manifest below the root is no input, and is not
        // taken for this app's (it sorts before the real one).
        write(
            root,
            "app/encore.app",
            r#"{"id": "legacy", "api": {"protos": ["nowhere"]}}"#,
        );

        let discovery = discover_files(&[root.to_path_buf()]);
        let roles: BTreeMap<PathBuf, FileRole> = discovery
            .files
            .iter()
            .map(|f| {
                let rel = Path::new(&f.path).strip_prefix(root).unwrap().to_path_buf();
                (rel, f.role)
            })
            .collect();

        assert_eq!(
            roles.get(Path::new("encore.app.json")),
            Some(&FileRole::AppManifest)
        );
        assert_eq!(roles.get(Path::new("app/encore.app")), None);
        assert_eq!(
            roles.get(Path::new("users/encore.service.json")),
            Some(&FileRole::EncoreService)
        );
        assert_eq!(
            roles.get(Path::new("users/openapi.yaml")),
            Some(&FileRole::OpenApiSpec)
        );
        assert_eq!(
            roles.get(Path::new("users/schema.graphql")),
            Some(&FileRole::GraphQlSchema)
        );
        // Proto dirs are walked recursively; include roots from encore.app.json too.
        assert_eq!(
            roles.get(Path::new("users/proto/users.proto")),
            Some(&FileRole::Proto)
        );
        assert_eq!(
            roles.get(Path::new("users/proto/nested/common.proto")),
            Some(&FileRole::Proto)
        );
        assert_eq!(
            roles.get(Path::new("shared/types.proto")),
            Some(&FileRole::Proto)
        );
        // Unreferenced files with spec-like extensions are not ingested.
        assert!(!roles.contains_key(Path::new("users/notes.yaml")));
        assert!(!roles.contains_key(Path::new("stray.proto")));
    }

    #[test]
    fn missing_references_are_skipped_quietly() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "missing.yaml"}, {"type": "grpc", "protos": "no-such-dir"}]} }"#,
        );

        let discovery = discover_files(&[root.to_path_buf()]);
        // Only the config itself: the missing spec file and dir produce no
        // inputs and no warnings (the validate step owns the diagnostics).
        assert_eq!(discovery.files.len(), 1);
        assert!(discovery.warnings.is_empty(), "{:?}", discovery.warnings);
    }

    /// Python's environments and tools' caches are no source: skipped by
    /// name, and a virtual environment by its `pyvenv.cfg` whatever it is
    /// called; a directory called as one is but without the marker is
    /// walked. Discovery and the session's walker agree.
    #[test]
    fn environments_and_caches_are_not_walked() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "svc/api.py", "");
        write(root, "settings/env/config.py", "");
        for dir in ENVIRONMENT_DIRS {
            write(root, &format!("svc/{dir}/lib/pkg/__init__.py"), "");
        }
        // `python -m venv env`: no `.gitignore` of its own before 3.13.
        write(root, "env/pyvenv.cfg", "home = /usr/bin\n");
        write(root, "env/lib/python3.12/site-packages/pkg/__init__.py", "");

        let rel = |path: &Path| path.strip_prefix(root).unwrap().to_path_buf();
        let mut discovered: Vec<PathBuf> = discover_files(&[root.to_path_buf()])
            .files
            .iter()
            .map(|f| rel(Path::new(&f.path)))
            .collect();
        discovered.sort();
        assert_eq!(
            discovered,
            ["settings/env/config.py", "svc/api.py"].map(PathBuf::from)
        );

        let mut walked: Vec<PathBuf> = app_walker(root)
            .build()
            .flatten()
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .map(|e| rel(e.path()))
            .collect();
        walked.sort();
        assert_eq!(walked, discovered);

        let site = root.join("env/lib/python3.12/site-packages/pkg/__init__.py");
        assert!(in_virtualenv(root, &site));
        assert!(in_virtualenv(root, &root.join("env")));
        assert!(!in_virtualenv(root, &root.join("settings/env/config.py")));
        assert!(
            !in_virtualenv(&root.join("env"), &site),
            "the root is no part of it"
        );
    }

    #[test]
    fn go_in_a_directory_go_ignores_is_not_parsed() {
        let tmp = tempfile::tempdir().unwrap();
        // The app is itself in a `testdata` directory, as test fixtures are:
        // only what is below its root counts.
        let root = tmp.path().join("testdata").join("app");
        write(&root, "go.mod", "module example.com/app\n");
        write(&root, "svc/svc.go", "package svc\n");
        write(&root, "svc/testdata/fixture.go", "package fixture\n");
        write(&root, "testdata/mod/go.mod", "module example.com/fixture\n");
        write(&root, "testdata/mod/main.go", "package main\n");
        write(&root, "svc/_old/old.go", "package old\n");
        write(&root, ".scratch/try.go", "package main\n");
        // Only Go ignores these directories.
        write(&root, "web/testdata/page.ts", "export {};\n");
        write(&root, "web/_drafts/draft.ts", "export {};\n");

        let discovery = discover_files(std::slice::from_ref(&root));
        let mut files: Vec<PathBuf> = discovery
            .files
            .iter()
            .map(|f| {
                Path::new(&f.path)
                    .strip_prefix(&root)
                    .unwrap()
                    .to_path_buf()
            })
            .collect();
        files.sort();
        assert_eq!(
            files,
            [
                "go.mod",
                "svc/svc.go",
                "web/_drafts/draft.ts",
                "web/testdata/page.ts"
            ]
            .map(PathBuf::from)
        );
    }

    #[test]
    fn spec_refs_include_dirs_for_watching() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "grpc", "protos": "proto"}]} }"#,
        );
        let configs = vec![(
            root.join("users/encore.service.json")
                .to_string_lossy()
                .into_owned(),
            std::fs::read_to_string(root.join("users/encore.service.json")).unwrap(),
        )];
        let refs = referenced_spec_files(None, &configs);
        assert_eq!(refs.dirs, vec![root.join("users/proto")]);
    }
}
