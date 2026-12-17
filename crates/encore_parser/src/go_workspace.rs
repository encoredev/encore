//! The Go semantic layer's inputs, mirrored from the workspace.
//!
//! `encore_gotypes` owns its own salsa inputs (its `SourceFile`s, the
//! `GoWorkspace`, the `Toolchain`), and inputs cannot be created inside
//! tracked queries — so the mirror is maintained here, by the same non-query
//! code that owns the parser's own inputs ([`crate::build_workspace`] and the
//! session's edit path). Dual input, single writer: every write to a Go
//! file's text goes through [`GoMirror`], so the two views cannot desync.
//!
//! Mirrored Go files keep the parser's own `file_id`, which is what lets a
//! diagnostic map back to a workspace file without a lookup table.
//!
//! # The toolchain
//!
//! Dependency resolution degrades gracefully: with no toolchain facts the
//! analysis still sees the app's own module (exactly the pre-semantic-layer
//! behavior). The session seeds two kinds of facts, both as plain filesystem
//! work — never from a query:
//!
//! - The Infra SDK module (`sdk.encore.dev/v2`), walked from the installation's
//!   own paths. Deliberately *not* resolved through `go list`: the app's
//!   `go.mod` may name a published copy, and resolving resources against it
//!   rather than the local SDK could read the wrong declarations.
//! - The build list, from `go list -m -json all` ([`golist_facts::module_graph`])
//!   — run in the app's module, or its own `go.work`, whose `go.mod` the CLI
//!   keeps on its SDK — and kept on disk until a `go.mod`, `go.sum` or
//!   `go.work` it was read from changes. A dependency
//!   package is found through it when an import first needs it: its
//!   directory is where its module (or the standard library) puts it, and
//!   its files are read from there (see `encore_gotypes::dep_package`). The
//!   session lists it at seed and when one of those files changes, and
//!   downloads a module an import needs that is not on disk yet (see
//!   `ParseSession::refresh_go_deps`); it lands through
//!   [`GoMirror::set_module_graph`].

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use encore_gotypes::{
    AppModule, BuildContext, DiskLoader, FileLoader, GoWorkspace, Loader, ModuleGraph, PkgFacts,
    Toolchain,
};
use salsa::Setter;

use crate::Db;
use crate::queries::{FileRole, SourceFile};
use crate::trace;

/// The mirror of the workspace's Go view: the semantic layer's inputs, and
/// the map that keeps them in step with the parser's own.
pub struct GoMirror {
    pub ws: GoWorkspace,
    /// Workspace path → the mirrored input.
    files: BTreeMap<String, encore_gotypes::SourceFile>,
    /// The runtime modules' packages: the toolchain's known packages, but
    /// for those kept from an earlier session (see
    /// [`GoMirror::set_module_graph`]).
    runtime: Arc<BTreeMap<Arc<str>, PkgFacts>>,
    /// The toolchain's loader, which notes the directories it lists.
    loader: Arc<ListingLoader>,
}

/// The disk loader, noting the directories it lists: those of the
/// dependency packages found through the build list, and the ones tried for
/// them (see `encore_gotypes::dep_package`).
#[derive(Default)]
struct ListingLoader {
    listed: std::sync::Mutex<std::collections::BTreeSet<Arc<str>>>,
}

impl FileLoader for ListingLoader {
    fn read(&self, path: &str) -> Option<Arc<str>> {
        DiskLoader.read(path)
    }

    fn read_head(&self, path: &str, len: usize) -> Option<Arc<str>> {
        DiskLoader.read_head(path, len)
    }

    fn list(&self, dir: &str) -> Option<Vec<Arc<str>>> {
        if let Ok(mut listed) = self.listed.lock() {
            listed.insert(Arc::from(dir));
        }
        DiskLoader.list(dir)
    }
}

impl GoMirror {
    /// Builds the mirror for a workspace's files. `facts` are the packages
    /// known outright, the runtime modules' (see
    /// [`golist_facts::runtime_modules`]); every other dependency is found
    /// through the build list, once the session has listed it (see
    /// [`GoMirror::set_module_graph`]). Creation takes `&mut db`
    /// to link each workspace file to its mirror (see
    /// [`SourceFile::go_mirror`]).
    pub fn new(
        db: &mut dyn Db,
        source_files: &[SourceFile],
        facts: golist_facts::Facts,
    ) -> GoMirror {
        let _span = trace::span!("go_mirror");
        let runtime = Arc::new(facts.packages);
        let loader = Arc::new(ListingLoader::default());
        let toolchain = Toolchain::builder(
            runtime.clone(),
            Arc::new(ModuleGraph::default()),
            Loader(loader.clone()),
            BuildContext::default(),
            0,
        )
        .durability(salsa::Durability::HIGH)
        .new(&*db);

        let mut mirror_files = BTreeMap::new();
        let (files, modules) = collect(db, source_files, &mut mirror_files);
        GoMirror {
            ws: GoWorkspace::builder(toolchain, files, modules, false)
                .durability(salsa::Durability::MEDIUM)
                .new(&*db),
            files: mirror_files,
            runtime,
            loader,
        }
    }

    /// Install the runtime packages on a session's first Go import,
    /// before it has resolved any dependencies through a build list.
    pub(crate) fn load_runtime(&mut self, db: &mut dyn salsa::Database) {
        self.runtime = Arc::new(golist_facts::runtime_modules().packages);
        if !self.runtime.is_empty() {
            self.ws
                .toolchain(db)
                .set_packages(db)
                .to(self.runtime.clone());
        }
    }

    /// The directories listed for dependency packages since the last call:
    /// where the packages found through the build list are (see
    /// [`golist_facts::import_path_of`]).
    pub fn take_listed_dirs(&self) -> std::collections::BTreeSet<Arc<str>> {
        self.loader
            .listed
            .lock()
            .map(|mut listed| std::mem::take(&mut *listed))
            .unwrap_or_default()
    }

    /// Replaces the build list dependency packages are found through (see
    /// `encore_gotypes::dep_package`), and the packages an earlier session
    /// found through it (see [`golist_facts::kept_packages`]), which are
    /// known instead of found again. Whether it changed.
    pub fn set_module_graph(
        &mut self,
        db: &mut dyn salsa::Database,
        listing: &golist_facts::ModuleListing,
        kept: &BTreeMap<Arc<str>, PkgFacts>,
    ) -> bool {
        let graph = golist_facts::graph_of(listing);
        let context = golist_facts::build_context_of(listing);
        let toolchain = self.ws.toolchain(db);
        let mut changed = false;
        // The runtime modules' own facts win: they are never the build list's.
        let mut packages = kept.clone();
        packages.extend(self.runtime.iter().map(|(k, v)| (k.clone(), v.clone())));
        if **toolchain.packages(db) != packages {
            toolchain
                .set_packages(db)
                .with_durability(salsa::Durability::HIGH)
                .to(Arc::new(packages));
            changed = true;
        }
        if *toolchain.build_context(db) != context {
            toolchain
                .set_build_context(db)
                .with_durability(salsa::Durability::HIGH)
                .to(context);
            changed = true;
        }
        if **toolchain.modules(db) != graph {
            toolchain
                .set_modules(db)
                .with_durability(salsa::Durability::HIGH)
                .to(Arc::new(graph));
            changed = true;
        }
        changed
    }

    /// Reconciles the mirror with the workspace's current file set: new Go
    /// files gain inputs, removed ones drop out, and the module table follows
    /// the `go.mod`s. Text updates go through [`GoMirror::set_text`] instead —
    /// this is the set-membership path, for the session's edit loop.
    pub fn sync(&mut self, db: &mut dyn salsa::Database, source_files: &[SourceFile]) {
        let (files, modules) = collect(db, source_files, &mut self.files);
        let live: std::collections::BTreeSet<u32> = files.iter().map(|f| f.file_id(db)).collect();
        self.files.retain(|_, sf| live.contains(&sf.file_id(db)));

        if self.ws.files(db) != &files {
            self.ws.set_files(db).to(files);
        }
        if self.ws.modules(db) != &modules {
            self.ws.set_modules(db).to(modules);
        }
    }

    /// Turns the `Test`/`ExternalTest` package variants on or off.
    ///
    /// The variants themselves (and their scoping — `foo_test` importing the
    /// package under test sees the `Test` variant, never a merged scope) are
    /// the semantic layer's, already in place. What this does *not* do is
    /// ingest `_test.go` files: [`crate::file_role`] deliberately skips them,
    /// and feeding them in is `encore test`'s integration to make — the mode
    /// that wants test-only declarations analyzed supplies the files and
    /// flips this.
    pub fn set_parse_tests(&mut self, db: &mut dyn salsa::Database, on: bool) {
        if self.ws.parse_tests(db) != on {
            self.ws.set_parse_tests(db).to(on);
        }
    }

    /// Updates one mirrored file's text, if it is a Go file the mirror holds.
    /// Only on real change, so salsa can backdate no-op saves.
    pub fn set_text(&mut self, db: &mut dyn salsa::Database, path: &str, text: &str) {
        if let Some(&sf) = self.files.get(path)
            && &**sf.text(db) != text
        {
            sf.set_text(db).to(Arc::from(text));
        }
    }
}

/// The mirrored file list and module table for the workspace's current files,
/// creating inputs for Go files not yet mirrored, and linking each workspace
/// file to its mirror (see [`SourceFile::go_mirror`]).
fn collect(
    db: &mut dyn salsa::Database,
    source_files: &[SourceFile],
    mirrored: &mut BTreeMap<String, encore_gotypes::SourceFile>,
) -> (Vec<encore_gotypes::SourceFile>, Vec<AppModule>) {
    let mut files: Vec<encore_gotypes::SourceFile> = Vec::new();
    let mut modules: Vec<AppModule> = Vec::new();

    for &sf in source_files {
        match sf.role(db) {
            FileRole::Go => {
                let path = sf.path(db).clone();
                let mirror = *mirrored.entry(path.clone()).or_insert_with(|| {
                    encore_gotypes::SourceFile::builder(
                        Arc::from(go_path(&path)),
                        Arc::from(sf.text(db).as_str()),
                        sf.file_id(db),
                    )
                    .durability(salsa::Durability::MEDIUM)
                    .new(&*db)
                });
                if sf.go_mirror(db) != Some(mirror) {
                    sf.set_go_mirror(db).to(Some(mirror));
                }
                files.push(mirror);
            }
            FileRole::GoMod => {
                if let Some(module_path) = parse_module_path(sf.text(db)) {
                    modules.push(AppModule {
                        path: Arc::from(module_path.as_str()),
                        dir: Arc::from(module_dir(sf.path(db))),
                    });
                }
            }
            _ => {}
        }
    }
    files.sort_by_key(|f| f.path(db).clone());
    // Longest root first, so nested modules win lexical resolution.
    modules.sort_by(|a, b| b.dir.len().cmp(&a.dir.len()).then(a.dir.cmp(&b.dir)));
    (files, modules)
}

/// Reads the `module` line out of a `go.mod`.
pub fn parse_module_path(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find_map(|line| line.strip_prefix("module "))
        .map(|rest| rest.trim().trim_matches('"').to_string())
}

/// A workspace path as the Go semantic layer names its files and module
/// directories: `/`-separated (see [`encore_gotypes::SourceFile::path`]). A
/// Windows path's `\` separators become `/`, which Windows reads as the same
/// separator; elsewhere a `\` is part of a name, and stays.
pub(crate) fn go_path(path: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        std::borrow::Cow::Owned(path.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

/// The directory of the module whose `go.mod` is at `go_mod`, a workspace
/// path, as the Go semantic layer names it (see [`go_path`]): an
/// [`AppModule`]'s `dir`.
pub(crate) fn module_dir(go_mod: &str) -> String {
    parent_dir(&go_path(go_mod)).to_string()
}

fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(idx) => &path[..idx],
        None => "",
    }
}

/// Building the dependency index outside the edit loop.
pub mod golist_facts {
    use std::path::PathBuf;
    use std::process::Command;

    use super::*;

    /// The dependency index handed to the mirror.
    #[derive(Default)]
    pub struct Facts {
        pub packages: BTreeMap<Arc<str>, PkgFacts>,
    }

    /// The modules whose facts always come from [`runtime_modules`]' lexical
    /// walk, never from the build list: the modules the app is compiled with
    /// are the installation's.
    const RUNTIME_MODULES: [&str; 2] = [
        encore_lib::gomod::INFRA_SDK_MODULE,
        encore_lib::gomod::API_FRAMEWORK_MODULE,
    ];

    /// Whether an import path belongs to one of the runtime modules.
    pub fn in_runtime_module(path: &str) -> bool {
        RUNTIME_MODULES.iter().any(|m| {
            path == *m
                || path
                    .strip_prefix(m)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// Why [`dependency_facts`] could not build the index.
    #[derive(Debug, thiserror::Error)]
    pub enum DepFactsError {
        /// No Encore installation resolvable. The session treats this as a
        /// silent skip — the same degradation [`runtime_modules`] already
        /// makes — rather than a warning.
        #[error(transparent)]
        Toolchain(#[from] encore_lib::toolchain::Error),
        #[error("could not read {path}: {source}")]
        Read {
            path: PathBuf,
            source: std::io::Error,
        },
        #[error("could not write {path}: {source}")]
        Write {
            path: PathBuf,
            source: std::io::Error,
        },
        #[error(transparent)]
        GoList(#[from] encore_gotypes::golist::Error),
    }

    /// Runs `go list -deps` over the modules at `module_dirs`, in one run, and
    /// decodes the third-party and stdlib facts. `app_modules` are the
    /// directories of all the app's own modules (`module_dirs` among them).
    ///
    /// The session no longer lists packages (see [`module_graph`]): this is
    /// what the packages found through the build list are checked against.
    ///
    /// The list runs in the first module, in the app's own `go.work` if it has
    /// one: the modules of one `go.work` are listed in one run, which lists
    /// what a run per module would at the cost of one; a module in none is
    /// listed alone ([`list_groups`] groups them so). The SDK is what the
    /// modules' `go.mod` files require, which the CLI keeps on its own SDK.
    ///
    /// Blocking (a subprocess, possibly a module download on a cold cache):
    /// for the session's seed and go.mod-change paths, never per edit.
    pub fn dependency_facts(
        module_dirs: &[PathBuf],
    ) -> Result<BTreeMap<Arc<str>, PkgFacts>, DepFactsError> {
        let Some(first) = module_dirs.first() else {
            return Ok(BTreeMap::new());
        };
        let _span = trace::span!("go_list", modules = module_dirs.len());

        let mut args = vec![
            "list".to_string(),
            "-e".to_string(),
            "-deps".to_string(),
            format!("-json={}", encore_gotypes::golist::JSON_FIELDS),
        ];
        // `./...` for the module the list runs in, and a directory pattern
        // for each of the others: relative when under it, absolute otherwise.
        for dir in module_dirs {
            let pattern = match dir.strip_prefix(first) {
                Ok(rel) => Path::new(".").join(rel).join("..."),
                Err(_) => std::path::absolute(dir)
                    .unwrap_or_else(|_| dir.clone())
                    .join("..."),
            };
            args.push(pattern.to_string_lossy().into_owned());
        }

        // The Go on `PATH`: the one a Go service is built and run with, so the
        // stdlib facts describe the GOROOT the build uses.
        let out = Command::new("go")
            .args(&args)
            .current_dir(first)
            .env("GO111MODULE", "on")
            .env("CGO_ENABLED", "1")
            .output()
            .map_err(encore_gotypes::golist::Error::Spawn)
            .map_err(DepFactsError::GoList)?;
        let _span = trace::span!("go_list_decode");
        if !out.status.success() {
            return Err(DepFactsError::GoList(
                encore_gotypes::golist::Error::Failed {
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                },
            ));
        }
        let output = encore_gotypes::golist::parse(&out.stdout)?;
        Ok(output.packages)
    }

    /// One module of the build list, as `go list -m -json all` has it.
    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub struct ListedModule {
        pub path: String,
        /// What to download it by (`path@version`), when it is not on disk:
        /// its replacement's, if it is replaced by another module.
        pub version_ref: Option<String>,
        /// Where its source is: in the module cache, or a local directory it
        /// is replaced by. `None` until it has been downloaded.
        pub dir: Option<String>,
    }

    /// The build list of a group of the app's modules, and the standard
    /// library's root.
    #[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
    pub struct ModuleListing {
        pub modules: Vec<ListedModule>,
        pub goroot: Option<String>,
        /// The module cache: where a module whose files never change is.
        pub modcache: Option<String>,
        /// The target the toolchain builds for, and the build tags it
        /// satisfies: what choosing a package's files takes. `tags` are its
        /// tool tags (`goexperiment.*`, `arm64.v8.0`) and the ones `-tags`
        /// sets, in `GOFLAGS`.
        pub goos: String,
        pub goarch: String,
        pub tags: Vec<String>,
        pub release_tags: Vec<String>,
    }

    /// The Go environment a listing is of: every variable that changes the
    /// build list, the standard library or the build tags.
    type GoEnv = BTreeMap<String, String>;

    const GO_ENV_VARS: [&str; 11] = [
        "GOVERSION",
        "GOROOT",
        "GOMODCACHE",
        "GOFLAGS",
        "GOOS",
        "GOARCH",
        "GOEXPERIMENT",
        "GOAMD64",
        "GOARM64",
        "GOARM",
        "CGO_ENABLED",
    ];

    fn failed(stderr: String) -> DepFactsError {
        DepFactsError::GoList(encore_gotypes::golist::Error::Failed { stderr })
    }

    fn go_env() -> Result<GoEnv, DepFactsError> {
        let _span = trace::span!("go_env");
        let out = Command::new("go")
            .args(["env", "-json"])
            .args(GO_ENV_VARS)
            .output()
            .map_err(encore_gotypes::golist::Error::Spawn)
            .map_err(DepFactsError::GoList)?;
        if !out.status.success() {
            return Err(failed(String::from_utf8_lossy(&out.stderr).into_owned()));
        }
        serde_json::from_slice(&out.stdout).map_err(|err| failed(format!("`go env -json`: {err}")))
    }

    /// The build tags the toolchain satisfies beyond GOOS and GOARCH, as
    /// go/build's default context has them: its tool tags (`goexperiment.*`,
    /// `arm64.v8.0`) and the `-tags` of `GOFLAGS`, and its `go1.N` release
    /// tags.
    fn build_tags(dir: &Path) -> Result<(Vec<String>, Vec<String>), DepFactsError> {
        let _span = trace::span!("go_build_tags");
        let out = Command::new("go")
            .args([
                "list",
                "-e",
                "-f",
                "{{join context.ToolTags \" \"}} {{join context.BuildTags \" \"}}|{{join context.ReleaseTags \" \"}}",
                "unsafe",
            ])
            .current_dir(dir)
            .env("GOWORK", "off")
            .env("CGO_ENABLED", "1")
            .output()
            .map_err(encore_gotypes::golist::Error::Spawn)
            .map_err(DepFactsError::GoList)?;
        if !out.status.success() {
            return Err(failed(String::from_utf8_lossy(&out.stderr).into_owned()));
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let (tools, releases) = text.trim().split_once('|').unwrap_or((text.trim(), ""));
        let words = |s: &str| s.split_whitespace().map(str::to_string).collect();
        Ok((words(tools), words(releases)))
    }

    /// The version of [`ModuleListing`]'s form, part of a kept listing's key:
    /// a listing kept in another form is listed again rather than read with
    /// what it lacks left empty.
    const LISTING_FORMAT: u32 = 2;

    /// A listing kept on disk, with what it was read from: valid while its
    /// key matches and every file it records still hashes the same.
    #[derive(serde::Serialize, serde::Deserialize)]
    struct CachedListing {
        key: u64,
        /// The `go.mod`, `go.sum` and `go.work` files the build list was
        /// read from, outside the module cache (whose files never change),
        /// and a hash of each.
        inputs: Vec<(String, u64)>,
        listing: ModuleListing,
    }

    fn hash_of(bytes: &[u8]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        hasher.finish()
    }

    /// The hash of the file at `path`, or of its absence.
    fn file_hash(path: &Path) -> u64 {
        match std::fs::read(path) {
            Ok(bytes) => hash_of(&bytes),
            Err(_) => 0,
        }
    }

    /// The build list of the modules at `module_dirs`, from `go list -m
    /// -json all` in the first (see [`dependency_facts`] for the grouping),
    /// or from the listing kept
    /// beside it on disk when nothing it was read from has changed — unless
    /// `fresh`. A module graph is all that is listed: a package's files are
    /// read from its module's directory when an import first needs them
    /// (see `encore_gotypes::dep_package`), so the list takes a fraction of
    /// what listing every package did, and none at all from the cache.
    pub fn module_graph(
        module_dirs: &[PathBuf],
        fresh: bool,
    ) -> Result<ModuleListing, DepFactsError> {
        module_graph_with_env(module_dirs, fresh, &mut None)
    }

    /// List each workspace separately, sharing only the environment for this
    /// refresh. Unlike the list commands, `go env` runs in the parser's own
    /// working directory for every group. Retry after a failed lookup.
    pub(crate) fn module_graphs(
        app_modules: &[PathBuf],
        fresh: bool,
    ) -> impl Iterator<Item = (Vec<PathBuf>, Result<ModuleListing, DepFactsError>)> {
        let mut env = None;
        list_groups(app_modules).into_iter().map(move |group| {
            let listing = module_graph_with_env(&group, fresh, &mut env);
            (group, listing)
        })
    }

    fn module_graph_with_env(
        module_dirs: &[PathBuf],
        fresh: bool,
        shared_env: &mut Option<GoEnv>,
    ) -> Result<ModuleListing, DepFactsError> {
        let Some(first) = module_dirs.first() else {
            return Ok(ModuleListing {
                modules: Vec::new(),
                goroot: None,
                modcache: None,
                goos: String::new(),
                goarch: String::new(),
                tags: Vec::new(),
                release_tags: Vec::new(),
            });
        };
        let _span = trace::span!("go_list_modules", modules = module_dirs.len());
        let env = match shared_env {
            Some(env) => env,
            None => shared_env.insert(go_env()?),
        };
        let var = |name: &str| env.get(name).cloned().unwrap_or_default();
        let author_work = crate::discover::find_go_work(first);

        let key = {
            use std::hash::{Hash, Hasher};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            LISTING_FORMAT.hash(&mut hasher);
            file_hash(&first.join("go.mod")).hash(&mut hasher);
            author_work.as_deref().map(file_hash).hash(&mut hasher);
            env.hash(&mut hasher);
            module_dirs.hash(&mut hasher);
            hasher.finish()
        };
        let workdir = encore_lib::gomod::work_dir(first);
        let _ = std::fs::create_dir_all(&workdir);
        let cache = workdir.join("modules.json");
        if !fresh {
            let cached = std::fs::read(&cache)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<CachedListing>(&bytes).ok());
            // A module cache's files never change, but they can go: a cleaned
            // or pruned cache. A module listed as on disk that is not is
            // listed again, as not downloaded, so it is downloaded.
            if let Some(cached) = cached.filter(|c| {
                c.key == key
                    && c.inputs
                        .iter()
                        .all(|(path, hash)| file_hash(Path::new(path)) == *hash)
                    && c.listing
                        .modules
                        .iter()
                        .filter_map(|m| m.dir.as_deref())
                        .all(|dir| Path::new(dir).is_dir())
            }) {
                return Ok(cached.listing);
            }
        }

        let out = Command::new("go")
            .args(["list", "-m", "-e", "-json", "all"])
            .current_dir(first)
            .env("GO111MODULE", "on")
            .output()
            .map_err(encore_gotypes::golist::Error::Spawn)
            .map_err(DepFactsError::GoList)?;
        if !out.status.success() {
            return Err(DepFactsError::GoList(
                encore_gotypes::golist::Error::Failed {
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                },
            ));
        }
        let (tags, release_tags) = build_tags(first)?;
        let goroot = var("GOROOT");
        let modcache = var("GOMODCACHE");
        let listing = ModuleListing {
            modules: decode_modules(&out.stdout)?,
            goroot: (!goroot.is_empty()).then_some(goroot),
            modcache: (!modcache.is_empty()).then(|| modcache.clone()),
            goos: var("GOOS"),
            goarch: var("GOARCH"),
            tags,
            release_tags,
        };

        // What the list read that can change: every module's go.mod and
        // go.sum outside the module cache, and the author's go.work.
        let mut inputs: Vec<PathBuf> = listing
            .modules
            .iter()
            .filter_map(|m| m.dir.as_deref())
            .filter(|dir| modcache.is_empty() || !dir.starts_with(&modcache))
            .flat_map(|dir| [Path::new(dir).join("go.mod"), Path::new(dir).join("go.sum")])
            .collect();
        if let Some(work) = author_work {
            inputs.push(work.with_file_name("go.work.sum"));
            inputs.push(work);
        }
        let cached = CachedListing {
            key,
            inputs: inputs
                .iter()
                .map(|path| (path.to_string_lossy().into_owned(), file_hash(path)))
                .collect(),
            listing: listing.clone(),
        };
        // A listing that cannot be kept is listed again next time, nothing
        // worse.
        if let Ok(bytes) = serde_json::to_vec(&cached) {
            keep_file(&cache, &bytes);
        }
        Ok(listing)
    }

    /// Writes `bytes` to `path` by rename, as the go.work is: a concurrent
    /// reader sees one version or the other. Best effort.
    fn keep_file(path: &Path, bytes: &[u8]) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let tmp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, bytes)
            .and_then(|()| std::fs::rename(&tmp, path))
            .is_err()
        {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Dependency packages found through a listing in an earlier session,
    /// as `packages.json` beside the listing keeps them: valid while the
    /// listing is the same one (`key`, a hash of it).
    #[derive(serde::Serialize, serde::Deserialize)]
    struct KeptPackages {
        key: u64,
        packages: BTreeMap<String, KeptPackage>,
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct KeptPackage {
        name: String,
        dir: String,
        files: Vec<String>,
    }

    /// Where the packages found through the listing of the app's modules
    /// are kept: beside the listing of the first, in its build work
    /// directory.
    fn kept_packages_file(first_module: &Path) -> PathBuf {
        let dir = std::path::absolute(first_module).unwrap_or_else(|_| first_module.to_path_buf());
        encore_lib::gomod::work_dir(&dir).join("packages.json")
    }

    /// The import path of the package in `dir` under `listing`: in the
    /// module whose directory holds it (the innermost), or in the standard
    /// library or its vendored copy. The reverse of
    /// `encore_gotypes::ModuleGraph::package_dirs`.
    pub fn import_path_of(listing: &ModuleListing, dir: &str) -> Option<String> {
        let dir = Path::new(dir);
        let below = |root: &Path| {
            let rest = dir.strip_prefix(root).ok()?;
            Some(rest.to_string_lossy().replace('\\', "/"))
        };
        let join = |base: &str, rest: String| match rest.is_empty() {
            true => base.to_string(),
            false if base.is_empty() => rest,
            false => format!("{base}/{rest}"),
        };
        let module = listing
            .modules
            .iter()
            .filter_map(|m| {
                let root = m.dir.as_deref()?;
                Some((m, root.len(), below(Path::new(root))?))
            })
            .max_by_key(|(_, len, _)| *len);
        if let Some((m, _, rest)) = module {
            return Some(join(&m.path, rest));
        }
        let src = Path::new(listing.goroot.as_deref()?).join("src");
        let rest = below(&src.join("vendor")).or_else(|| below(&src))?;
        (!rest.is_empty()).then_some(rest)
    }

    fn listing_key(listing: &ModuleListing) -> u64 {
        serde_json::to_vec(listing).map_or(0, |bytes| hash_of(&bytes))
    }

    /// Whether the files in `dir` never change: it is in the standard
    /// library or the module cache, whose directories are named by version.
    /// What a package must be in for it to be kept across sessions.
    pub fn unchanging(listing: &ModuleListing, dir: &str) -> bool {
        let under = |root: &Option<String>| {
            root.as_deref()
                .is_some_and(|root| !root.is_empty() && Path::new(dir).starts_with(root))
        };
        under(&listing.goroot) || under(&listing.modcache)
    }

    /// The dependency packages an earlier session found through `listing`
    /// (see [`keep_packages`]), for the semantic layer to take as known
    /// instead of finding them again; none if it was another listing. One
    /// whose directory has gone (the module cache was cleaned) is left out.
    pub fn kept_packages(
        first_module: &Path,
        listing: &ModuleListing,
    ) -> BTreeMap<Arc<str>, PkgFacts> {
        let _span = trace::span!("kept_packages");
        let Some(kept) = std::fs::read(kept_packages_file(first_module))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<KeptPackages>(&bytes).ok())
            .filter(|kept| kept.key == listing_key(listing))
        else {
            return BTreeMap::new();
        };
        kept.packages
            .into_iter()
            .filter(|(_, pkg)| unchanging(listing, &pkg.dir) && Path::new(&pkg.dir).is_dir())
            .map(|(path, pkg)| {
                let facts = PkgFacts {
                    name: Arc::from(pkg.name),
                    dir: Arc::from(pkg.dir),
                    go_files: pkg.files.into_iter().map(Arc::from).collect(),
                    test_go_files: Vec::new(),
                    x_test_go_files: Vec::new(),
                };
                (Arc::from(path), facts)
            })
            .collect()
    }

    /// Keeps `packages`, found through `listing`, for the next session's
    /// [`kept_packages`]. Only the ones in a directory whose files never
    /// change (see [`unchanging`]) are kept.
    pub fn keep_packages(
        first_module: &Path,
        listing: &ModuleListing,
        packages: &BTreeMap<Arc<str>, PkgFacts>,
    ) {
        let kept = KeptPackages {
            key: listing_key(listing),
            packages: packages
                .iter()
                .filter(|(_, facts)| unchanging(listing, &facts.dir))
                .map(|(path, facts)| {
                    let pkg = KeptPackage {
                        name: facts.name.to_string(),
                        dir: facts.dir.to_string(),
                        files: facts.go_files.iter().map(|f| f.to_string()).collect(),
                    };
                    (path.to_string(), pkg)
                })
                .collect(),
        };
        let file = kept_packages_file(first_module);
        if let (Ok(bytes), Some(dir)) = (serde_json::to_vec(&kept), file.parent())
            && std::fs::create_dir_all(dir).is_ok()
        {
            keep_file(&file, &bytes);
        }
    }

    /// The module graph of a listing, for the semantic layer.
    pub fn graph_of(listing: &ModuleListing) -> ModuleGraph {
        let modules = listing
            .modules
            .iter()
            .filter_map(|m| {
                Some(encore_gotypes::DepModule {
                    path: Arc::from(m.path.as_str()),
                    dir: Arc::from(m.dir.as_deref()?),
                })
            })
            .collect();
        ModuleGraph::new(modules, listing.goroot.as_deref().map(Arc::from))
    }

    /// The build context of a listing: the toolchain's target and tags, or
    /// the host's when the listing did not say.
    pub fn build_context_of(listing: &ModuleListing) -> BuildContext {
        let host = BuildContext::default();
        let or_host = |value: &str, host: Arc<str>| match value.is_empty() {
            true => host,
            false => Arc::from(value),
        };
        BuildContext {
            goos: or_host(&listing.goos, host.goos),
            goarch: or_host(&listing.goarch, host.goarch),
            tags: listing.tags.iter().map(|t| Arc::from(t.as_str())).collect(),
            release_tags: listing
                .release_tags
                .iter()
                .map(|t| Arc::from(t.as_str()))
                .collect(),
        }
    }

    /// The modules of `go list -m -json` output: a stream of JSON objects.
    fn decode_modules(stdout: &[u8]) -> Result<Vec<ListedModule>, DepFactsError> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Module {
            path: String,
            #[serde(default)]
            version: String,
            #[serde(default)]
            dir: String,
            #[serde(default)]
            replace: Option<Box<Module>>,
        }
        let mut modules = Vec::new();
        for module in serde_json::Deserializer::from_slice(stdout).into_iter::<Module>() {
            let module = module.map_err(|err| {
                DepFactsError::GoList(encore_gotypes::golist::Error::Failed {
                    stderr: format!("decoding `go list -m -json`: {err}"),
                })
            })?;
            // A module replaced by another module is downloaded as that one;
            // replaced by a directory, it is never downloaded.
            let version_ref = match &module.replace {
                Some(r) if !r.version.is_empty() => Some(format!("{}@{}", r.path, r.version)),
                Some(_) => None,
                None if !module.version.is_empty() => {
                    Some(format!("{}@{}", module.path, module.version))
                }
                None => None,
            };
            modules.push(ListedModule {
                path: module.path,
                version_ref,
                dir: (!module.dir.is_empty()).then_some(module.dir),
            });
        }
        Ok(modules)
    }

    /// Downloads `modules` (`path@version`s) into the module cache, from
    /// `module_dir`: what a module the build list names takes before its
    /// packages can be read. Blocking, and possibly a network fetch.
    pub fn download_modules(module_dir: &Path, modules: &[String]) -> Result<(), DepFactsError> {
        let _span = trace::span!("go_mod_download", modules = modules.len());
        let out = Command::new("go")
            .args(["mod", "download"])
            .args(modules)
            .current_dir(module_dir)
            .env("GO111MODULE", "on")
            .output()
            .map_err(encore_gotypes::golist::Error::Spawn)
            .map_err(DepFactsError::GoList)?;
        if !out.status.success() {
            return Err(DepFactsError::GoList(
                encore_gotypes::golist::Error::Failed {
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                },
            ));
        }
        Ok(())
    }

    /// `app_modules` grouped by the author `go.work` above them, in order:
    /// the modules [`dependency_facts`] can list in one run. A module in no
    /// `go.work` is a group of its own: the go command lists only the
    /// workspace or module it runs in.
    pub fn list_groups(app_modules: &[PathBuf]) -> Vec<Vec<PathBuf>> {
        let mut groups: Vec<(Option<PathBuf>, Vec<PathBuf>)> = Vec::new();
        for dir in app_modules {
            let work = crate::discover::find_go_work(dir);
            match groups
                .iter_mut()
                .find(|(w, _)| work.is_some() && *w == work)
            {
                Some((_, group)) => group.push(dir.clone()),
                None => groups.push((work, vec![dir.clone()])),
            }
        }
        groups.into_iter().map(|(_, group)| group).collect()
    }

    /// The facts of Encore's own modules, the Infra SDK and the API
    /// framework, walked from the installation's paths. Empty when the SDK is
    /// not resolvable (unit tests), which degrades to app-only analysis.
    pub fn runtime_modules() -> Facts {
        let _span = trace::span!("runtime_modules");
        let mut facts = Facts::default();
        if let Ok(root) = encore_lib::toolchain::infra_sdk_path() {
            walk_module(&mut facts, encore_lib::gomod::INFRA_SDK_MODULE, &root);
        }
        if let Ok(Some(root)) = encore_lib::toolchain::api_framework_path() {
            walk_module(&mut facts, encore_lib::gomod::API_FRAMEWORK_MODULE, &root);
        }
        facts
    }

    /// Adds every package of the module rooted at `root` to the facts. The
    /// package-clause name is left empty — `encore_gotypes` resolves it from
    /// the first file's header on demand.
    fn walk_module(facts: &mut Facts, module_path: &str, root: &Path) {
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut go_files: Vec<Arc<str>> = Vec::new();
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                let path = entry.path();
                if path.is_dir() {
                    if !name.starts_with('.')
                        && !name.starts_with('_')
                        && name != "testdata"
                        && name != "vendor"
                    {
                        stack.push(path);
                    }
                } else if name.ends_with(".go")
                    && !name.ends_with("_test.go")
                    && !name.starts_with('.')
                    && !name.starts_with('_')
                {
                    go_files.push(Arc::from(name));
                }
            }
            if go_files.is_empty() {
                continue;
            }
            go_files.sort();

            let rel = dir
                .strip_prefix(root)
                .ok()
                .and_then(|p| p.to_str())
                .unwrap_or("");
            let import_path = if rel.is_empty() {
                module_path.to_string()
            } else {
                format!("{module_path}/{}", rel.replace('\\', "/"))
            };
            facts.packages.insert(
                Arc::from(import_path.as_str()),
                PkgFacts {
                    name: Arc::from(""),
                    dir: Arc::from(dir.to_string_lossy().as_ref()),
                    go_files,
                    test_go_files: Vec::new(),
                    x_test_go_files: Vec::new(),
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::golist_facts::{ListedModule, ModuleListing, import_path_of, unchanging};

    fn listing() -> ModuleListing {
        let module = |path: &str, dir: Option<&str>| ListedModule {
            path: path.to_string(),
            version_ref: None,
            dir: dir.map(str::to_string),
        };
        ModuleListing {
            modules: vec![
                module("example.org/lib", Some("/mod/example.org/lib@v1.0.0")),
                // Nested in the other's path, and its directory in the other's.
                module(
                    "example.org/lib/v2x",
                    Some("/mod/example.org/lib@v1.0.0/v2x"),
                ),
                module("example.org/local", Some("/src/local")),
                module("example.org/gone", None),
            ],
            goroot: Some("/goroot".to_string()),
            modcache: Some("/mod".to_string()),
            goos: "linux".to_string(),
            goarch: "amd64".to_string(),
            tags: Vec::new(),
            release_tags: Vec::new(),
        }
    }

    /// A directory's import path is the one `ModuleGraph::package_dirs`
    /// finds the directory for.
    #[test]
    fn a_directory_is_the_package_its_module_or_the_standard_library_puts_there() {
        let listing = listing();
        let of = |dir: &str| import_path_of(&listing, dir);
        assert_eq!(
            of("/mod/example.org/lib@v1.0.0").as_deref(),
            Some("example.org/lib")
        );
        assert_eq!(
            of("/mod/example.org/lib@v1.0.0/sub/pkg").as_deref(),
            Some("example.org/lib/sub/pkg")
        );
        // The innermost module's.
        assert_eq!(
            of("/mod/example.org/lib@v1.0.0/v2x/a").as_deref(),
            Some("example.org/lib/v2x/a")
        );
        assert_eq!(of("/src/local/x").as_deref(), Some("example.org/local/x"));
        assert_eq!(of("/goroot/src/net/http").as_deref(), Some("net/http"));
        assert_eq!(
            of("/goroot/src/vendor/golang.org/x/net/idna").as_deref(),
            Some("golang.org/x/net/idna")
        );
        assert_eq!(of("/goroot/src"), None);
        assert_eq!(of("/elsewhere/pkg"), None);
    }

    /// Only the standard library's and the module cache's packages are kept
    /// across sessions: a local module's files are the author's to change.
    #[test]
    fn only_the_standard_library_and_the_module_cache_never_change() {
        let listing = listing();
        assert!(unchanging(&listing, "/goroot/src/fmt"));
        assert!(unchanging(&listing, "/mod/example.org/lib@v1.0.0/sub"));
        assert!(!unchanging(&listing, "/src/local/x"));
        // By path element, not by prefix.
        assert!(!unchanging(&listing, "/modified/pkg"));
        let mut unknown = listing;
        unknown.goroot = None;
        unknown.modcache = None;
        assert!(!unchanging(&unknown, "/goroot/src/fmt"));
    }

    #[test]
    fn a_module_directory_is_named_with_slashes() {
        assert_eq!(super::module_dir("/app/users/go.mod"), "/app/users");
        if cfg!(windows) {
            assert_eq!(super::module_dir(r"C:\app\users\go.mod"), "C:/app/users");
        } else {
            // Not a separator there: part of the directory's name.
            assert_eq!(super::module_dir(r"/app/a\b/go.mod"), r"/app/a\b");
        }
    }
}
