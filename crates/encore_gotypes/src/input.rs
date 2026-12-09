//! The salsa inputs: the app's own Go source, and everything outside it.
//!
//! Three inputs, three rates of change:
//!
//! - [`SourceFile`] — one app Go file. Its `text` is what an edit sets, so it
//!   is the LOW-durability ground truth.
//! - [`GoWorkspace`] — the file set and the module layout that turns a
//!   directory into an import path. The one input a consumer holds.
//! - [`Toolchain`] — the build list (`go list -m -json all`) and the packages
//!   known outright, the I/O seam for reading dependency and stdlib source,
//!   and the build target. Everything on it is HIGH durability and set
//!   together as one session event: dependencies changing *always* means the
//!   build list was listed again, so `modules`, `packages`, `loader` and
//!   `epoch` move in lockstep and no field can lag another.
//!
//! # Why dependency reads are not inputs
//!
//! Salsa inputs must not be created inside tracked queries (each execution
//! would mint a fresh id, so downstream memos would never be reused). Instead,
//! dependency file reads are *memoized impure queries* over [`Toolchain`]'s
//! loader — sound because dependency source lives in Go's read-only module
//! cache and cannot change without the session re-running `go list`, which
//! replaces the whole `Toolchain` state anyway. See [`crate::file`].

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

/// One Go source file belonging to the app's own module(s) — the mutable
/// ground truth, mirrored from the consumer's own file inputs.
#[salsa::input(debug)]
pub struct SourceFile {
    /// The file's path as the workspace names it, '/'-separated. [`crate::parse`]
    /// deliberately never reads it, so a move does not re-parse.
    #[returns(ref)]
    pub path: Arc<str>,
    /// The file's contents. The field an edit sets.
    #[returns(ref)]
    pub text: Arc<str>,
    /// Stable id, assigned by the consumer, used to hand positions back
    /// without salsa types. Never reused across files.
    pub file_id: u32,
}

/// The app's own Go source: the file set plus the module layout. The one
/// input you hold; everything else is reached through it.
#[salsa::input(debug)]
pub struct GoWorkspace {
    /// The toolchain state, carried here so every query keyed on a package
    /// reaches it without a second parameter.
    pub toolchain: Toolchain,
    /// Every app Go file, in canonical path order.
    #[returns(ref)]
    pub files: Vec<SourceFile>,
    /// The app's modules: (module path, module root dir). Longest root first,
    /// so nested modules win over their parent.
    #[returns(ref)]
    pub modules: Vec<AppModule>,
    /// Whether the `Test`/`ExternalTest` package variants are materialized.
    /// When false they simply do not exist, so nothing can read them.
    pub parse_tests: bool,
}

/// Everything outside the app: the resolved dependency graph, the read seam
/// for dependency + stdlib source, and the build target.
#[salsa::input(debug)]
pub struct Toolchain {
    /// Packages whose facts are known outright, keyed by import path: the
    /// runtime modules', walked from the installation, and the ones an
    /// earlier session found through the same build list. Any other
    /// dependency is found through [`Toolchain::modules`].
    #[returns(ref)]
    pub packages: Arc<BTreeMap<Arc<str>, PkgFacts>>,
    /// The modules of the build list and where each is on disk, and the
    /// standard library's root: where a dependency package's directory is
    /// found, and its files read, when an import first needs it (see
    /// [`crate::pkg::dep_package`]). Empty when the session could not list
    /// them — app-only analysis still works.
    #[returns(ref)]
    pub modules: Arc<ModuleGraph>,
    /// Reads a dependency/stdlib file's bytes.
    ///
    /// INVARIANT: for a fixed `Toolchain` state, `loader.read(p)` returns the
    /// same bytes for the same `p`. Dependencies live in Go's read-only module
    /// cache, so this holds in practice; the session bumps `epoch` on any
    /// watcher event under a dependency root, `go.mod`, or `go.sum`.
    #[returns(ref)]
    pub loader: Loader,
    /// GOOS / GOARCH / build tags, for filename and `//go:build` filtering of
    /// the app's own files (dependency file lists arrive pre-filtered).
    #[returns(ref)]
    pub build_context: BuildContext,
    /// Bumped whenever anything under a dependency root may have changed.
    /// Disk-reading queries read it, which is what makes a bump re-read.
    pub epoch: u64,
}

/// The read seam for source outside the workspace. A newtype so the input
/// field has a `Debug` and so tests can drop in an in-memory implementation.
#[derive(Clone)]
pub struct Loader(pub Arc<dyn FileLoader>);

impl fmt::Debug for Loader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Loader(..)")
    }
}

/// Reads a dependency/stdlib file's bytes. Implementations: a disk reader in
/// the session layer, an in-memory map in tests.
pub trait FileLoader: Send + Sync + 'static {
    /// The bytes at `path`, or `None` if unreadable. Failure is not an error:
    /// a package whose source cannot be read resolves to nothing, and the
    /// consumer reports it at whatever referred to the package.
    fn read(&self, path: &str) -> Option<Arc<str>>;

    /// The names of the files (not directories) in the directory at `dir`,
    /// sorted, or `None` if it cannot be listed.
    fn list(&self, dir: &str) -> Option<Vec<Arc<str>>>;

    /// About the first `len` bytes of the file at `path` (cut back to a
    /// character boundary), or all of it if it is shorter: what reading a
    /// file's package clause takes, without reading the rest.
    fn read_head(&self, path: &str, len: usize) -> Option<Arc<str>> {
        let text = self.read(path)?;
        if text.len() <= len {
            return Some(text);
        }
        let mut end = len;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Some(Arc::from(&text[..end]))
    }
}

/// The build list's modules, from `go list -m -json all`, and where the
/// standard library is: what an import path's package directory is found
/// from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModuleGraph {
    /// Longest path first, so that a module nested in another's path wins.
    modules: Vec<DepModule>,
    /// `GOROOT`, the standard library's sources being under its `src`.
    goroot: Option<Arc<str>>,
}

/// One module of the build list, and the directory its source is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepModule {
    pub path: Arc<str>,
    pub dir: Arc<str>,
}

impl ModuleGraph {
    pub fn new(mut modules: Vec<DepModule>, goroot: Option<Arc<str>>) -> Self {
        modules.sort_by(|a, b| b.path.len().cmp(&a.path.len()).then(a.path.cmp(&b.path)));
        modules.dedup_by(|a, b| a.path == b.path);
        Self { modules, goroot }
    }

    pub fn modules(&self) -> &[DepModule] {
        &self.modules
    }

    pub fn goroot(&self) -> Option<&str> {
        self.goroot.as_deref()
    }

    /// The directories `import_path`'s package may be in, most likely first:
    /// under the module whose path it is in, as Go resolves it; for a path
    /// with no dot in its first element, under the standard library; and
    /// last the standard library's vendored copy, which is where the
    /// standard library's own `golang.org/x` imports are.
    ///
    /// None for an import path Go would reject as one: one with an empty,
    /// `.` or `..` element, a backslash or a leading `/`, which could name a
    /// directory outside the module or the standard library.
    pub fn package_dirs(&self, import_path: &str) -> Vec<String> {
        if !is_clean_import_path(import_path) {
            return Vec::new();
        }
        let mut dirs = Vec::new();
        let module = self.modules.iter().find(|m| {
            import_path == &*m.path
                || import_path
                    .strip_prefix(&*m.path)
                    .is_some_and(|rest| rest.starts_with('/'))
        });
        if let Some(m) = module {
            let rest = &import_path[m.path.len()..];
            dirs.push(format!("{}{rest}", m.dir));
        }
        if let Some(goroot) = &self.goroot {
            let first = import_path.split('/').next().unwrap_or("");
            if module.is_none() && !first.contains('.') {
                dirs.push(format!("{goroot}/src/{import_path}"));
            }
            dirs.push(format!("{goroot}/src/vendor/{import_path}"));
        }
        dirs
    }
}

/// Whether `path` is an import path whose elements stay below the directory
/// it is joined to: `/`-separated, each element neither empty nor made of
/// dots only, and no backslash (a separator on Windows) or NUL.
fn is_clean_import_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', '\0'])
        && path
            .split('/')
            .all(|elem| !elem.is_empty() && !elem.bytes().all(|b| b == b'.'))
}

/// One module of the app's own source tree.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct AppModule {
    /// The module path, e.g. `example.com/app`.
    pub path: Arc<str>,
    /// The directory the module root is at, as the workspace names it.
    pub dir: Arc<str>,
}

/// One dependency package's facts, known outright: walked from the runtime
/// modules, or from `go list -deps -json` (see [`crate::golist`]).
///
/// `go list` has already applied build-constraint filtering, so the file
/// lists here are the files that build for the target — no re-filtering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PkgFacts {
    /// The name in the package clause. A real answer, not a guess — this is
    /// what replaces resolving an import's name by edit distance.
    pub name: Arc<str>,
    /// The directory holding the package's files, on disk.
    pub dir: Arc<str>,
    /// Files compiled into the package proper.
    pub go_files: Vec<Arc<str>>,
    /// `_test.go` files in the package itself (`package foo`).
    pub test_go_files: Vec<Arc<str>>,
    /// `_test.go` files in the external test package (`package foo_test`).
    pub x_test_go_files: Vec<Arc<str>>,
}

/// The build target, for filtering the app's own files. Dependency file lists
/// arrive pre-filtered from `go list`, so this only matters for app packages.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct BuildContext {
    pub goos: Arc<str>,
    pub goarch: Arc<str>,
    /// Extra build tags considered satisfied (beyond goos/goarch and the
    /// implicit `gc`/`cgo` style tags Go always sets): the toolchain's own
    /// (`goexperiment.*`, `arm64.v8.0`) and the caller's.
    pub tags: Vec<Arc<str>>,
    /// The `go1.N` release tags the toolchain satisfies. Empty when not
    /// known, and every one is then assumed satisfied, as by a current
    /// toolchain.
    pub release_tags: Vec<Arc<str>>,
}

impl Default for BuildContext {
    /// The host target, which is what `encore run` builds for.
    fn default() -> Self {
        BuildContext {
            // Rust names macOS what Go names darwin.
            goos: match std::env::consts::OS {
                "macos" => "darwin".into(),
                other => other.into(),
            },
            goarch: match std::env::consts::ARCH {
                "x86_64" => "amd64".into(),
                "aarch64" => "arm64".into(),
                other => other.into(),
            },
            tags: Vec::new(),
            release_tags: Vec::new(),
        }
    }
}
