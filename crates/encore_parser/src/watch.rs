//! The watch layer: ignore configuration, the watched-file set, and per-service
//! build fingerprints — all modelled as salsa inputs and tracked queries so a
//! file (or ignore-file) change recomputes only what it affects.
//!
//! This is the incremental engine behind `encore run`'s live-reload (see the
//! daemon's [`crate::session::ParseSession`], which drives these inputs from a
//! filesystem watcher):
//!
//! ```text
//!   IgnoreRules(entries)  ─┐
//!   Workspace(files) ──────┼─► watched_paths ──► WatchSet   (what to watch / reload on)
//!   EmbedContents(files) ──┘
//!
//!   Workspace(files) ──► file_hash(file) ─┐
//!   app_metadata(ws) ─► fingerprint_files ┤
//!   deps::service_closure(ws, config) ────┼─► service_fingerprints ─► Fingerprints
//!   service_clients ─► client_fingerprints ┤     (restart a service iff its hash changed)
//!   EmbedContents(files) ─────────────────┘
//! ```
//!
//! The standalone gitignore matcher ([`CompiledIgnore`] / [`WatchFilter`]) is the
//! plain-Rust counterpart the watcher uses to test *arbitrary* event paths
//! (including not-yet-known files); it is built from the same ignore-file
//! contents that feed [`IgnoreRules`].

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

use crate::db::Db;
use crate::deps::service_closure;
use crate::queries::{SourceFile, Workspace, app_metadata};

/// The filenames whose contents are treated as gitignore-syntax ignore rules.
///
/// In order of precedence: in one directory, an `.encoreignore`'s rules decide
/// before a `.gitignore`'s, as the walker's do (a custom ignore file wins over
/// `.gitignore`). [`CompiledIgnore`] takes the first decision, so entries of
/// one directory are listed in this order.
pub const IGNORE_FILE_NAMES: &[&str] = &[".encoreignore", ".gitignore"];

/// Where `path`'s file name is in [`IGNORE_FILE_NAMES`]: its precedence.
pub fn ignore_file_rank(path: &Path) -> Option<usize> {
    let name = path.file_name()?.to_str()?;
    IGNORE_FILE_NAMES.iter().position(|n| *n == name)
}

/// One ignore file's contents, tagged with the directory its patterns are
/// relative to (gitignore patterns are anchored to the file's directory).
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct IgnoreFileContent {
    /// The directory containing the ignore file — the base its patterns anchor to.
    pub base_dir: String,
    /// The raw file contents (one pattern per line, `#` comments, etc.).
    pub text: String,
}

/// The app's ignore configuration: the app root plus every discovered
/// `.gitignore` / `.encoreignore`'s contents. A salsa input so editing any
/// ignore file re-runs only [`watched_paths`], not the parse.
#[salsa::input]
pub struct IgnoreRules {
    #[returns(ref)]
    pub app_root: String,
    #[returns(ref)]
    pub entries: Vec<IgnoreFileContent>,
}

/// A file embedded by application code (Go's `//go:embed`), with the source
/// file that embeds it and a content hash. Embedded files are watched, and
/// count for every service compiled from their embedder — even though they
/// are not parser input.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct EmbeddedFile {
    /// The path of the source file whose directive embeds this file.
    pub embedder: String,
    /// The embedded file's absolute path.
    pub path: String,
    /// A content hash of the embedded file.
    pub hash: u64,
}

/// The set of embedded (non-parsed) files. A salsa input the session refreshes
/// from the directives the parse surfaces (see `ParseSession::refresh_embeds`).
#[salsa::input]
pub struct EmbedContents {
    #[returns(ref)]
    pub files: Vec<EmbeddedFile>,
}

/// The watched-file set: which files trigger a reload and which directories
/// contain them. Span-free and `Eq`, so it backdates when an ignore-file edit
/// leaves the set unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::Update)]
pub struct WatchSet {
    /// Absolute paths of files that, when changed, should trigger a reload.
    pub files: Vec<String>,
    /// Absolute paths of directories containing watched files.
    pub dirs: Vec<String>,
}

/// The paths a reload should watch: every workspace source file plus every
/// embedded file, minus anything the ignore rules exclude. Depends on the file
/// set, the ignore rules, and the embed set — but not on the parse, so an
/// ignore-file edit recomputes this without re-parsing.
#[salsa::tracked]
pub fn watched_paths(
    db: &dyn Db,
    ws: Workspace,
    rules: IgnoreRules,
    embeds: EmbedContents,
) -> WatchSet {
    let matcher = CompiledIgnore::build(rules.app_root(db), rules.entries(db));
    let mut files = BTreeSet::new();
    let mut dirs = BTreeSet::new();

    let mut add = |path: &str| {
        let p = Path::new(path);
        // Workspace inputs are files. Avoid a filesystem lookup for each
        // one. An `.env.local` sets variables however gitignored it is.
        if matcher.is_ignored_as(p, false) && !crate::dotenv::is_dotenv_file(p) {
            return;
        }
        if let Some(parent) = p.parent() {
            dirs.insert(parent.to_string_lossy().into_owned());
        }
        files.insert(path.to_string());
    };

    for file in ws.files(db) {
        add(file.path(db));
    }
    // Embedded files are watched even when they are not a parser source type,
    // and even when ignored: Go embeds a gitignored `dist/` all the same.
    for embed in embeds.files(db) {
        let p = Path::new(&embed.path);
        if let Some(parent) = p.parent() {
            dirs.insert(parent.to_string_lossy().into_owned());
        }
        files.insert(embed.path.clone());
    }

    WatchSet {
        files: files.into_iter().collect(),
        dirs: dirs.into_iter().collect(),
    }
}

/// A single service's build fingerprint: a content hash over everything that
/// affects how that service runs.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct ServiceFingerprint {
    pub service: String,
    pub hash: u64,
}

/// Per-service build fingerprints, sorted by service name. Comparing this map
/// against the previous one tells a live-reload exactly which services'
/// "build output" changed and therefore need restarting.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::Update)]
pub struct Fingerprints {
    pub entries: Vec<ServiceFingerprint>,
}

/// A content hash of one source file. A tracked query so an unchanged file
/// backdates and [`service_fingerprints`] only re-folds the services whose
/// files actually changed.
#[salsa::tracked]
pub fn file_hash(db: &dyn Db, file: SourceFile) -> u64 {
    let mut h = DefaultHasher::new();
    file.path(db).hash(&mut h);
    file.text(db).hash(&mut h);
    h.finish()
}

/// Group the files that contribute to restart fingerprints once per layout.
/// A body edit that preserves the metadata can reuse this grouping. Read
/// the hashes separately so a content change still reaches its consumers.
#[derive(Default, PartialEq, Eq, salsa::Update)]
struct FingerprintFiles {
    roots: crate::queries::ServiceRoots,
    configs: Vec<SourceFile>,
    per_service: HashMap<String, Vec<SourceFile>>,
    shared: Vec<SourceFile>,
    app_dotenv: Vec<SourceFile>,
}

#[salsa::tracked(returns(ref))]
fn fingerprint_files(db: &dyn Db, ws: Workspace) -> FingerprintFiles {
    let meta = app_metadata(db, ws);
    let mut files = FingerprintFiles {
        roots: crate::queries::ServiceRoots::new(&meta.services),
        ..Default::default()
    };
    let dotenv_scopes = crate::dotenv::scopes(db, ws);
    let mut owned: HashMap<&str, Vec<SourceFile>> = HashMap::new();
    for &file in ws.files(db) {
        if file.role(db) == crate::FileRole::EncoreService {
            files.configs.push(file);
        }
        // A process reads its environment once, as it starts: an `.env` file
        // restarts whom it sets variables for (ADR 0012), and one in a
        // directory whose files count for no one restarts nobody.
        if file.role(db) == crate::FileRole::DotEnv {
            let dir = Path::new(file.path(db).as_str()).parent();
            let scope = dotenv_scopes
                .iter()
                .find(|s| Some(Path::new(&s.dir)) == dir);
            match scope.map(|s| &s.service) {
                Some(None) => files.app_dotenv.push(file),
                Some(Some(service)) => owned.entry(service).or_default().push(file),
                None => {}
            }
            continue;
        }
        // Spec files and `encore.app.json` are *descriptive*: they change the app's
        // metadata, never how a service builds or runs, so they stay out of
        // restart fingerprints (an edit re-parses without restarting).
        // Frontend configs likewise: frontends have their own restart
        // semantics (the daemon reconciles their units from `ir::Frontend`).
        // Domain configs only classify what is under them, and their policies
        // only judge it. A suite's config says how its tests run.
        if matches!(
            file.role(db),
            crate::FileRole::AppManifest
                | crate::FileRole::EncoreFrontend
                | crate::FileRole::EncoreGateway
                | crate::FileRole::EncoreDomain
                | crate::FileRole::EncoreSystest
                | crate::FileRole::OpenApiSpec
                | crate::FileRole::GraphQlSchema
                | crate::FileRole::GraphQlQuery
                | crate::FileRole::Proto
        ) {
            continue;
        }
        let path = file.path(db);
        // Files owned by a frontend stay out of *service* fingerprints
        // entirely: they are neither a service's own sources nor shared code,
        // and the frontend's dev server watches them itself (HMR) — folding
        // them into `shared` would restart every service on any frontend edit.
        if owning_frontend(&meta.frontends, path) {
            continue;
        }
        // A suite's files likewise: test code is compiled into no service,
        // and an edited test must not restart the services it tests.
        if owning_suite(&meta.suites, path) {
            continue;
        }
        match files.roots.owner(path) {
            Some(name) => owned.entry(name).or_default().push(file),
            None => files.shared.push(file),
        }
    }
    files.per_service = owned
        .into_iter()
        .map(|(name, files)| (name.to_owned(), files))
        .collect();
    files
}

/// A spec edit changes the build inputs of services that compile its client.
/// The generators are fixed for the life of the daemon, so their inputs
/// stand for the generated files (ADR 0019). Hash these separately so an
/// unrelated source edit needn't copy and hash every consumer's specs.
#[salsa::tracked(returns(ref))]
fn client_fingerprints(db: &dyn Db, ws: Workspace) -> HashMap<String, u64> {
    crate::clients::service_clients(db, ws)
        .into_iter()
        .map(|consumer| {
            let mut h = DefaultHasher::new();
            consumer.lang.hash(&mut h);
            for client in &consumer.clients {
                client.surface.hash(&mut h);
            }
            (consumer.service, h.finish())
        })
        .collect()
}

/// The per-service build fingerprints. A service's fingerprint folds in the
/// hashes of its own files (those under its `root_dir`), the files outside it
/// that it is compiled from, its embedded files, and its run command.
///
/// "Compiled from" is the service's import closure ([`service_closure`]) when
/// its language's import graph is tracked. Otherwise every file not owned by a
/// service (shared code) is conservatively attributed to every service.
///
/// This is the "build output" identity the user asked restarts to key on: with
/// no real compiler yet it hashes inputs, and upgrades cleanly to hashing a
/// real build artifact later.
#[salsa::tracked]
pub fn service_fingerprints(db: &dyn Db, ws: Workspace, embeds: EmbedContents) -> Fingerprints {
    let files = fingerprint_files(db, ws);
    let roots = &files.roots;
    let app_dotenv: Vec<u64> = files
        .app_dotenv
        .iter()
        .map(|&file| file_hash(db, file))
        .collect();
    // Many services can reach the same shared files. Reuse the owner and
    // hash we already need here across all their import closures.
    let mut inputs = HashMap::with_capacity(ws.files(db).len());
    let mut shared = DefaultHasher::new();
    for &file in &files.shared {
        let hash = file_hash(db, file);
        inputs.insert(file, (None, hash));
        hash.hash(&mut shared);
    }
    let mut per_service = HashMap::new();
    for (name, owned) in &files.per_service {
        let mut hashes = Vec::with_capacity(owned.len());
        for &file in owned {
            let hash = file_hash(db, file);
            inputs.insert(file, (Some(name.as_str()), hash));
            hashes.push(hash);
        }
        hashes.sort_unstable();
        per_service.insert(name.as_str(), hashes);
    }
    let shared = shared.finish();

    // The files outside each service that its import closure reaches, by
    // service name; absent when the closure is not tracked. Alongside, the
    // paths of the whole closure, to attribute embedded files by embedder.
    let mut reached: std::collections::BTreeMap<String, Vec<u64>> =
        std::collections::BTreeMap::new();
    // A single //go:embed directive can expand to thousands of files.
    // Check membership once per run of files from the same source, keeping
    // the original hash order even if a source appears in several runs.
    let embeds: Vec<_> = embeds
        .files(db)
        .chunk_by(|a, b| a.embedder == b.embedder)
        .collect();
    let mut compiled: std::collections::BTreeMap<String, BTreeSet<&str>> =
        std::collections::BTreeMap::new();
    for &config in &files.configs {
        let Some(svc) = crate::queries::service(db, config) else {
            continue;
        };
        let Some(closure) = service_closure(db, ws, config) else {
            continue;
        };
        let mut hashes: Vec<u64> = closure
            .iter()
            .filter_map(|&file| {
                // A service may import a file skipped above (e.g. a frontend's).
                let (owner, hash) = *inputs
                    .entry(file)
                    .or_insert_with(|| (roots.owner(file.path(db)), file_hash(db, file)));
                (owner != Some(svc.name.as_str())).then_some(hash)
            })
            .collect();
        hashes.sort_unstable();
        if !embeds.is_empty() {
            compiled.insert(
                svc.name.clone(),
                closure.iter().map(|f| f.path(db).as_str()).collect(),
            );
        }
        reached.insert(svc.name, hashes);
    }

    let clients = client_fingerprints(db, ws);
    let entries = crate::queries::app_services(db, ws)
        .iter()
        .map(|svc| {
            let mut h = DefaultHasher::new();
            match reached.get(&svc.name) {
                Some(hashes) => hashes.hash(&mut h),
                None => shared.hash(&mut h),
            }
            svc.build.hash(&mut h);
            svc.run.hash(&mut h);
            svc.test.hash(&mut h);
            svc.root_dir.hash(&mut h);
            app_dotenv.hash(&mut h);
            // File hashes sorted so attribution order doesn't perturb the result.
            per_service
                .get(svc.name.as_str())
                .map(Vec::as_slice)
                .unwrap_or_default()
                .hash(&mut h);
            if let Some(hash) = clients.get(&svc.name) {
                hash.hash(&mut h);
            }
            // A service's embedded files are those its closure's sources embed
            // — or, untracked, those its own sources do.
            for &group in &embeds {
                let embedder = group[0].embedder.as_str();
                let embedded = match compiled.get(&svc.name) {
                    Some(paths) => paths.contains(embedder),
                    None => roots.owner(embedder) == Some(svc.name.as_str()),
                };
                if embedded {
                    for embed in group {
                        embed.path.hash(&mut h);
                        embed.hash.hash(&mut h);
                    }
                }
            }
            ServiceFingerprint {
                service: svc.name.clone(),
                hash: h.finish(),
            }
        })
        .collect();
    Fingerprints { entries }
}

/// Whether `path` lies under any frontend's `root_dir`.
fn owning_frontend(frontends: &[crate::ir::Frontend], path: &str) -> bool {
    let p = Path::new(path);
    frontends
        .iter()
        .any(|f| !f.root_dir.is_empty() && p.starts_with(&f.root_dir))
}

/// Whether `path` lies under any system test suite's `root_dir`.
fn owning_suite(suites: &[crate::ir::Suite], path: &str) -> bool {
    let p = Path::new(path);
    suites
        .iter()
        .any(|s| !s.root_dir.is_empty() && p.starts_with(&s.root_dir))
}

/// A compiled hierarchy of gitignore matchers, one per ignore file, queried
/// deepest-base-first so a nested `.gitignore` overrides a shallower one. Built
/// from in-memory contents (so it can be rebuilt incrementally without reading
/// disk) and shared by the salsa [`watched_paths`] query and the daemon's
/// [`WatchFilter`].
#[derive(Debug, Default)]
pub struct CompiledIgnore {
    /// Small rule sets are cheaper to scan directly, deepest first.
    matchers: Vec<(PathBuf, Gitignore)>,
    /// For larger trees, look up only the directories containing the path.
    by_dir: HashMap<PathBuf, Vec<Gitignore>>,
}

impl CompiledIgnore {
    /// Builds the matcher from each ignore file's directory and contents.
    /// Unparseable patterns are skipped rather than failing the build.
    pub fn build(_app_root: &str, entries: &[IgnoreFileContent]) -> Self {
        let mut rules = Self::default();
        // For a handful of ignore files, checking prefixes is cheaper than
        // hashing every ancestor. Keep the scan for relative bases as well:
        // an empty base is a prefix even of paths with no empty ancestor.
        let index =
            entries.len() > 8 && entries.iter().all(|e| Path::new(&e.base_dir).is_absolute());
        for entry in entries {
            let mut builder = GitignoreBuilder::new(&entry.base_dir);
            for line in entry.text.lines() {
                let _ = builder.add_line(None, line);
            }
            if let Ok(gi) = builder.build() {
                let base = PathBuf::from(&entry.base_dir);
                if index {
                    // Preserve .encoreignore before .gitignore within a directory.
                    rules.by_dir.entry(base).or_default().push(gi);
                } else {
                    rules.matchers.push((base, gi));
                }
            }
        }
        rules
            .matchers
            .sort_by_key(|(base, _)| std::cmp::Reverse(base.components().count()));
        rules
    }

    /// Whether `path` is excluded by the ignore rules. Consults the
    /// deepest-rooted applicable matcher first and returns on its first decision.
    pub fn is_ignored(&self, path: &Path) -> bool {
        self.is_ignored_as(path, path.is_dir())
    }

    fn is_ignored_as(&self, path: &Path, is_dir: bool) -> bool {
        let decision = |gi: &Gitignore| match gi.matched_path_or_any_parents(path, is_dir) {
            Match::Ignore(_) => Some(true),
            Match::Whitelist(_) => Some(false),
            Match::None => None,
        };
        if self.by_dir.is_empty() {
            self.matchers
                .iter()
                .filter(|(base, _)| path.starts_with(base))
                .find_map(|(_, gi)| decision(gi))
        } else {
            path.ancestors()
                .filter_map(|dir| self.by_dir.get(dir))
                .flatten()
                .find_map(decision)
        }
        .unwrap_or(false)
    }
}

/// The immutable part of a filter shared by sessions and their watchers.
/// A watcher can keep using its snapshot while the session builds the next.
struct WatchIndex {
    app_root: PathBuf,
    matcher: CompiledIgnore,
    watched: HashSet<PathBuf>,
    watched_dirs: HashSet<PathBuf>,
}

/// The watcher's pre-filter: given a filesystem event path, decide whether it
/// should wake the run loop. Built from the same ignore contents as
/// [`IgnoreRules`] plus the current [`WatchSet`], and republished whenever
/// either changes.
#[derive(Clone)]
pub struct WatchFilter {
    index: Arc<WatchIndex>,
    roots: Vec<PathBuf>,
    assets: Vec<PathBuf>,
    migrations: Vec<PathBuf>,
    configs: Vec<PathBuf>,
    specs: Vec<PathBuf>,
}

/// Only a path excluded by ignore rules can cause a sibling reload.
enum Reload {
    Direct,
    Ignored,
    Skip,
}

impl WatchFilter {
    pub fn new(app_root: &str, entries: &[IgnoreFileContent], watch_set: &WatchSet) -> Self {
        // A directory can disappear with just one event for the whole tree.
        // Index its ancestors once instead of scanning every watched file
        // for each event. WatchSet::dirs also includes empty spec directories.
        let mut watched_dirs = HashSet::new();
        for file in &watch_set.files {
            for dir in Path::new(file).ancestors().skip(1) {
                if watched_dirs.contains(dir) {
                    break;
                }
                watched_dirs.insert(dir.to_path_buf());
            }
        }
        Self {
            index: Arc::new(WatchIndex {
                app_root: PathBuf::from(app_root),
                matcher: CompiledIgnore::build(app_root, entries),
                watched: watch_set.files.iter().map(PathBuf::from).collect(),
                watched_dirs,
            }),
            roots: Vec::new(),
            assets: Vec::new(),
            migrations: Vec::new(),
            configs: Vec::new(),
            specs: Vec::new(),
        }
    }

    /// The same filter, also waking on a change to, in or above one of
    /// `dirs`: the API spec directories the services reference (proto
    /// directories, include roots). One that holds no watched file still
    /// matters when it goes: whether it exists is checked.
    pub fn with_spec_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.specs = dirs;
        self
    }

    /// The same filter, also waking on a config file (see
    /// [`encore_appconfig::files`]) directly in one of `dirs`: the directories
    /// configs are declared in, whose config files nothing parses but whose
    /// values the configs resolve to.
    pub fn with_config_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.configs = dirs;
        self
    }

    /// The same filter, also waking on any change under `dirs`: the SQL
    /// databases' migrations directories, whose files nothing parses but
    /// whose names are the app's migrations.
    pub fn with_migration_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.migrations = dirs;
        self
    }

    /// The same filter, also waking on any change under `dirs`: directories
    /// the app compiles files in from (a `//go:embed` pattern's), where a new
    /// file can join what is embedded.
    pub fn with_asset_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.assets = dirs;
        self
    }

    /// If a rename under an embed root came without its old name, include
    /// any watched files that disappeared there. The new name alone might
    /// not match a pattern, even though the old one did.
    pub fn missing_asset_paths(&self, destinations: &[PathBuf]) -> Vec<PathBuf> {
        let under_assets = |path: &PathBuf| self.assets.iter().any(|dir| path.starts_with(dir));
        if !destinations.iter().any(under_assets) {
            return Vec::new();
        }
        self.index
            .watched
            .iter()
            .filter(|path| under_assets(path) && !path.is_file())
            .cloned()
            .collect()
    }

    /// The same filter, also covering `roots`: directories outside the app root
    /// that the app is compiled from (a Go module `replace`d with a local
    /// directory, say), which the watcher must watch alongside the app root.
    pub fn with_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.roots = roots;
        self
    }

    /// The directories outside the app root to watch, recursively.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Whether a change to `path` should trigger a reload: never for an
    /// ignored path; always for an ignore file itself (the matcher/file-set
    /// must be rebuilt) or a known watched file (covers embedded assets); for
    /// a directory that holds or held watched files, or exists (one moved or
    /// deleted as a whole is reported by its own path alone); and for any
    /// not-yet-known file of a parser-relevant role.
    pub fn should_reload(&self, path: &Path) -> bool {
        matches!(self.reload(path), Reload::Direct)
    }

    fn reload(&self, path: &Path) -> Reload {
        // Embedded assets first: they are compiled in whether or not the
        // parser would read them — build output and gitignored files included.
        if self.assets.iter().any(|dir| path.starts_with(dir)) {
            return Reload::Direct;
        }
        // Mirror discovery's pruning: nothing under a never-descended dir
        // ([`SKIP_DIRS`]: build output, generated clients, VCS internals;
        // virtual environments and tools' caches) is parser input, even
        // when its extension looks like source. Checked first so the
        // daemon's own `encore_gen` writes can't loop a reload. Only below
        // the root, as the walk descends only from there: an app under
        // `~/.encore` (a migration's worktree) or `build/` is still one.
        if self.below_root(path).components().any(|c| {
            matches!(
                c,
                std::path::Component::Normal(name)
                    if name.to_str().is_some_and(crate::discover::is_skipped_dir_name)
            )
        }) {
            return Reload::Skip;
        }
        if is_ignore_file(path) {
            return if self.in_virtualenv(path) {
                Reload::Skip
            } else {
                Reload::Direct
            };
        }
        // Made or removed, it changes which directories the walk skips, as
        // an ignore file does: the session walks the app again.
        if crate::discover::is_virtualenv_marker(path) {
            return Reload::Direct;
        }
        // Listed whatever the ignore rules say, as the migrator reads them.
        if self.migrations.iter().any(|dir| path.starts_with(dir)) {
            return Reload::Direct;
        }
        // Ignored as the session lists them: a user override, gitignored by
        // design, all the same.
        let in_config_dir = path
            .parent()
            .is_some_and(|parent| self.configs.iter().any(|dir| dir == parent));
        if in_config_dir && encore_appconfig::files::is_config_file(path) {
            return if encore_appconfig::files::is_user_override(path)
                || !self.index.matcher.is_ignored(path)
            {
                Reload::Direct
            } else {
                Reload::Ignored
            };
        }
        // Watched whatever the ignore rules say: a file is watched although
        // ignored only because the app references it, as an API spec. A
        // directory moved or deleted as a whole is reported once, by its own
        // path, not by the files that were in it.
        if self.index.watched.contains(path) || self.index.watched_dirs.contains(path) {
            return Reload::Direct;
        }
        // A referenced spec directory, or one it is in, gone: perhaps empty,
        // so holding no watched file, but whether it exists is checked.
        if self
            .specs
            .iter()
            .any(|dir| path.starts_with(dir) || dir.starts_with(path))
        {
            return Reload::Direct;
        }
        // An `.env` file sets variables gitignored or not, as `.env.local` is
        // by design: whether it is in a directory whose files count is the
        // parse's to say, so any one reloads.
        if crate::dotenv::is_dotenv_file(path) {
            return Reload::Direct;
        }
        let is_dir = path.is_dir();
        if self.index.matcher.is_ignored_as(path, is_dir) {
            return Reload::Ignored;
        }
        // A directory moved in, likewise.
        if is_dir {
            return Reload::Direct;
        }
        // Classified as the session classifies a new file: a path in an
        // adopted local module against that module's directory, so the
        // directories Go ignores there wake nothing either.
        if crate::rooted_file_role(
            &self.index.app_root,
            self.roots.iter().map(PathBuf::as_path),
            path,
        )
        .is_some()
            && !self.in_virtualenv(path)
        {
            Reload::Direct
        } else {
            Reload::Skip
        }
    }

    /// `path` below the root it is in: the app root, or the deepest of the
    /// roots holding it. A path in none is all its own.
    fn below_root<'a>(&self, path: &'a Path) -> &'a Path {
        std::iter::once(&self.index.app_root)
            .chain(&self.roots)
            .filter_map(|root| path.strip_prefix(root).ok())
            .min_by_key(|rel| rel.components().count())
            .unwrap_or(path)
    }

    /// Whether `path` is in a virtual environment below the app root or one
    /// of the roots, which discovery skips whatever it is called. Asked last,
    /// of a path that would wake the run: it takes a look at each directory
    /// on the way.
    fn in_virtualenv(&self, path: &Path) -> bool {
        std::iter::once(&self.index.app_root)
            .chain(&self.roots)
            .any(|root| crate::discover::in_virtualenv(root, path))
    }

    /// The paths a change to `path` reloads: `path` when
    /// [`should_reload`](Self::should_reload) says so. TypeScript the ignore
    /// rules keep out reloads the JavaScript beside it instead: whether that
    /// is source depends on the TypeScript being there, ignored or not.
    pub fn reload_paths(&self, path: &Path) -> Vec<PathBuf> {
        match self.reload(path) {
            Reload::Direct => vec![path.to_path_buf()],
            Reload::Skip => Vec::new(),
            Reload::Ignored => crate::compiled_javascript(path)
                .into_iter()
                .filter(|js| {
                    (self.index.watched.contains(js) || js.is_file()) && self.should_reload(js)
                })
                .collect(),
        }
    }
}

/// Whether `path`'s file name is one of the ignore files ([`IGNORE_FILE_NAMES`]).
pub fn is_ignore_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| IGNORE_FILE_NAMES.contains(&name))
}
