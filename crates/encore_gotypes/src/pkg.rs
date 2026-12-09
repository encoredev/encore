//! Go packages: which files form one, in which variant.
//!
//! A directory holds up to three compilation units, and Go's own rule — not
//! v2's, which merged all three into one scope — is modelled here:
//!
//! - [`PkgVariant::Normal`]: the package as non-test code sees it.
//! - [`PkgVariant::Test`]: the same package name, plus its in-package
//!   `_test.go` files. A strict superset of `Normal`'s scope.
//! - [`PkgVariant::ExternalTest`]: the `foo_test` package. A *different*
//!   package that imports `foo` like any stranger.
//!
//! The `Test` variants exist only when the workspace's `parse_tests` is set;
//! when it is not, they are never created, so nothing can read them.
//!
//! Membership of the app's own packages is resolved lexically — a package's
//! import path is its module path plus its directory relative to the module
//! root — and filtered by build constraints (filename conventions plus
//! `//go:build`). Dependency packages arrive pre-filtered from `go list`
//! and are materialized on demand (a later phase).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::file::{FileOrigin, GoFile, file_header};
use crate::input::{BuildContext, GoWorkspace, SourceFile};

/// A dependency package, materialized on demand from the `go list` facts —
/// **the creator** of dependency [`Package`]s, one per import path. Its file
/// lists arrive pre-filtered by build constraints, so no re-filtering here.
///
/// Only the `Normal` variant exists for dependencies: their test packages
/// are out of scope (nothing Encore analyzes reaches into a dependency's
/// tests).
#[salsa::tracked]
pub fn dep_package<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    import_path: Arc<str>,
) -> Option<Package<'db>> {
    let toolchain = ws.toolchain(db);
    let Some(facts) = toolchain.packages(db).get(&import_path) else {
        return graph_package(db, ws, import_path);
    };
    let files: Vec<GoFile<'db>> = facts
        .go_files
        .iter()
        .filter(|name| !name.ends_with("encore.gen.go"))
        .map(|name| {
            GoFile::new(
                db,
                FileOrigin::Dep {
                    toolchain,
                    path: Arc::from(format!("{}/{name}", facts.dir)),
                },
            )
        })
        .collect();
    // `go list` supplies the name; facts built by walking a directory (the
    // runtime modules) leave it empty, and the package clause answers.
    let name = if facts.name.is_empty() {
        files
            .first()
            .and_then(|&f| file_header(db, f))
            .map(|h| h.package_name)
            .unwrap_or_else(|| Arc::from(""))
    } else {
        facts.name.clone()
    };
    Some(Package::new(
        db,
        ws,
        import_path,
        PkgVariant::Normal,
        name,
        facts.dir.clone(),
        files,
    ))
}

/// A dependency package found through the module graph: its directory is
/// where the build list's module (or the standard library) puts it, and its
/// files are those of the directory that build for the target, chosen as Go
/// chooses them — by name, then by build constraint — and that share the
/// package clause of the first.
fn graph_package<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    import_path: Arc<str>,
) -> Option<Package<'db>> {
    let toolchain = ws.toolchain(db);
    let ctx = toolchain.build_context(db).clone();
    // A listing is a disk read like any other: the epoch is what re-reads it.
    let _ = toolchain.epoch(db);
    for dir in toolchain.modules(db).package_dirs(&import_path) {
        let Some(names) = toolchain.loader(db).0.list(&dir) else {
            continue;
        };
        let mut name: Option<Arc<str>> = None;
        let mut files = Vec::new();
        for file_name in names.iter().filter(|n| is_package_file(n, &ctx)) {
            let f = GoFile::new(
                db,
                FileOrigin::Dep {
                    toolchain,
                    path: Arc::from(format!("{dir}/{file_name}")),
                },
            );
            let Some(clause) = crate::file::file_clause(db, f) else {
                continue;
            };
            if !constraint_matches(&clause.go_build, &clause.plus_build, &ctx)
                // go/build passes over these, as documentation.
                || &*clause.package_name == "documentation"
            {
                continue;
            }
            match &name {
                None => name = Some(clause.package_name.clone()),
                Some(name) if *name != clause.package_name => continue,
                Some(_) => {}
            }
            files.push(f);
        }
        let Some(name) = name else {
            continue;
        };
        return Some(Package::new(
            db,
            ws,
            import_path,
            PkgVariant::Normal,
            name,
            Arc::from(dir.as_str()),
            files,
        ));
    }
    None
}

/// Whether a file of a dependency's directory is a source file of its
/// package, by name: Go source, not a test, not one Go ignores (`_` and `.`
/// prefixes), not one generated for Encore, and built for the target.
fn is_package_file(name: &str, ctx: &BuildContext) -> bool {
    name.ends_with(".go")
        && !name.ends_with("_test.go")
        && !name.starts_with('_')
        && !name.starts_with('.')
        && !name.ends_with("encore.gen.go")
        && file_matches_target(name, ctx)
}

/// Which compilation unit of a directory a [`Package`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, salsa::Update)]
pub enum PkgVariant {
    /// The package proper: its non-test files.
    Normal,
    /// The package plus its in-package `_test.go` files. Same name, superset
    /// scope.
    Test,
    /// The external `foo_test` package: only its `_test.go` files, importing
    /// the `Test` variant like any other package.
    ExternalTest,
}

/// A Go compilation unit.
///
/// Identity is `(workspace, import path, variant)` — bare fields, hashed by
/// salsa to correlate the package across re-runs. `name`, `dir` and `files`
/// are `#[tracked]`, each its own dependency edge: adding a file to a package
/// changes `files` but not `name`, so import resolution in every file that
/// imports it backdates rather than re-running.
#[salsa::tracked(debug)]
pub struct Package<'db> {
    pub ws: GoWorkspace,
    #[returns(ref)]
    pub import_path: Arc<str>,
    pub variant: PkgVariant,

    /// The name in the package clause.
    #[tracked]
    #[returns(ref)]
    pub name: Arc<str>,
    /// The directory the package's files live in, as the workspace names it.
    #[tracked]
    #[returns(ref)]
    pub dir: Arc<str>,
    /// The package's buildable files, in name order.
    #[tracked]
    #[returns(ref)]
    pub files: Vec<GoFile<'db>>,
}

/// The app's own files, grouped by directory. Re-runs when the file set
/// changes; a text edit does not reach it (paths only).
#[salsa::tracked(returns(ref))]
pub fn app_dirs(db: &dyn salsa::Database, ws: GoWorkspace) -> BTreeMap<Arc<str>, Vec<SourceFile>> {
    let mut dirs: BTreeMap<Arc<str>, Vec<SourceFile>> = BTreeMap::new();
    for &file in ws.files(db) {
        let path = file.path(db);
        let Some(name) = file_name(path) else {
            continue;
        };
        if !name.ends_with(".go") || name.starts_with('_') || name.starts_with('.') {
            continue;
        }
        dirs.entry(Arc::from(parent_dir(path)))
            .or_default()
            .push(file);
    }
    // Name order within a directory, so package file lists are stable
    // regardless of workspace insertion order.
    for files in dirs.values_mut() {
        files.sort_by(|a, b| a.path(db).cmp(b.path(db)));
    }
    dirs
}

/// Every package of the app's own modules — **the creator** of app
/// [`Package`]s. One creator so identity is stable across revisions.
#[salsa::tracked(returns(ref))]
pub fn app_packages<'db>(db: &'db dyn salsa::Database, ws: GoWorkspace) -> Vec<Package<'db>> {
    let ctx = ws.toolchain(db).build_context(db).clone();
    let parse_tests = ws.parse_tests(db);
    let mut out = Vec::new();

    for (dir, files) in app_dirs(db, ws) {
        let Some(import_path) = import_path_of(db, ws, dir) else {
            continue;
        };

        // Partition the directory's buildable files by the variant they
        // belong to, reading each one's package clause.
        let mut normal: Vec<(GoFile<'db>, Arc<str>)> = Vec::new();
        let mut test: Vec<GoFile<'db>> = Vec::new();
        let mut external: Vec<GoFile<'db>> = Vec::new();
        let mut names: Vec<Arc<str>> = Vec::new();

        for &sf in files {
            let path = sf.path(db);
            let name = file_name(path).unwrap_or_default();
            let is_test = name.ends_with("_test.go");
            if is_test && !parse_tests {
                continue;
            }
            if !file_matches_target(name, &ctx) {
                continue;
            }

            let f = GoFile::new(db, FileOrigin::App(sf));
            let Some(header) = file_header(db, f) else {
                continue;
            };
            if !constraint_matches(&header.go_build, &header.plus_build, &ctx) {
                continue;
            }

            let clause = header.package_name.clone();
            if is_test {
                if clause.ends_with("_test") {
                    external.push(f);
                } else {
                    test.push(f);
                }
            } else {
                normal.push((f, clause.clone()));
                names.push(clause);
            }
        }

        // The package's name is its first file's clause; files disagreeing
        // with it are excluded rather than merged (illegal Go — the compiler
        // reports it; this layer only refuses to conflate two packages).
        let pkg_name = names.first().cloned();
        if let Some(pkg_name) = pkg_name.clone() {
            let files: Vec<GoFile<'db>> = normal
                .iter()
                .filter(|(_, clause)| *clause == pkg_name)
                .map(|&(f, _)| f)
                .collect();
            out.push(Package::new(
                db,
                ws,
                import_path.clone(),
                PkgVariant::Normal,
                pkg_name.clone(),
                dir.clone(),
                files,
            ));
        }

        if parse_tests {
            if !test.is_empty() {
                // `Test` is `Normal` plus the in-package test files — one
                // package, one scope, per Go's actual rule.
                let pkg_name = pkg_name.clone().unwrap_or_else(|| Arc::from(""));
                let mut files: Vec<GoFile<'db>> = normal
                    .iter()
                    .filter(|(_, clause)| **clause == *pkg_name)
                    .map(|&(f, _)| f)
                    .collect();
                files.extend(test.iter().copied());
                out.push(Package::new(
                    db,
                    ws,
                    import_path.clone(),
                    PkgVariant::Test,
                    pkg_name,
                    dir.clone(),
                    files,
                ));
            }
            if !external.is_empty() {
                let name = pkg_name
                    .map(|n| Arc::from(format!("{n}_test")))
                    .unwrap_or_else(|| Arc::from(""));
                out.push(Package::new(
                    db,
                    ws,
                    import_path.clone(),
                    PkgVariant::ExternalTest,
                    name,
                    dir.clone(),
                    external,
                ));
            }
        }
    }
    out
}

/// The import path a workspace directory maps to: the owning module's path
/// plus the directory relative to the module root. Purely lexical — Go's own
/// rule. `None` when no module contains the directory.
fn import_path_of(db: &dyn salsa::Database, ws: GoWorkspace, dir: &str) -> Option<Arc<str>> {
    // Longest root first, so nested modules win over their parent. A module
    // rooted at the workspace root has an empty dir and contains everything —
    // the join must not fabricate a leading slash.
    let module = ws
        .modules(db)
        .iter()
        .filter(|m| m.dir.is_empty() || dir == &*m.dir || dir.starts_with(&format!("{}/", m.dir)))
        .max_by_key(|m| m.dir.len())?;

    let rel = dir.strip_prefix(&*module.dir).unwrap_or("");
    let rel = rel.strip_prefix('/').unwrap_or(rel);
    Some(if rel.is_empty() {
        module.path.clone()
    } else {
        Arc::from(format!("{}/{rel}", module.path))
    })
}

// ---------------------------------------------------------------------------
// Build-constraint filtering
// ---------------------------------------------------------------------------

/// Whether a file participates in the target build, judged by its *name* —
/// Go's `_GOOS`, `_GOARCH` and `_GOOS_GOARCH` suffix conventions, as
/// go/build's `goodOSArchFile` reads them: the name up to its first `.`, and
/// of that only what follows the first `_` (so `linux.go` and `js.go` are
/// not constrained, and `linux_amd64.go` only by its architecture), with a
/// `_test` suffix dropped first.
fn file_matches_target(name: &str, ctx: &BuildContext) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    let Some(underscore) = stem.find('_') else {
        return true;
    };
    let mut parts: Vec<&str> = stem[underscore..].split('_').collect();
    if parts.last() == Some(&"test") {
        parts.pop();
    }
    match parts.as_slice() {
        [.., os, arch] if KNOWN_OS.contains(os) && KNOWN_ARCH.contains(arch) => {
            os_matches(os, ctx) && *arch == &*ctx.goarch
        }
        [.., last] if KNOWN_OS.contains(last) => os_matches(last, ctx),
        [.., last] if KNOWN_ARCH.contains(last) => *last == &*ctx.goarch,
        _ => true,
    }
}

/// Whether a GOOS name is satisfied by the target's: its own, and the ones
/// Go has some targets also satisfy (`android` builds `linux` files, `ios`
/// `darwin`'s and `illumos` `solaris`').
fn os_matches(os: &str, ctx: &BuildContext) -> bool {
    os == &*ctx.goos
        || matches!(
            (&*ctx.goos, os),
            ("android", "linux") | ("ios", "darwin") | ("illumos", "solaris")
        )
}

/// Whether a file's `//go:build` (or legacy `// +build`) constraint is
/// satisfied by the target.
fn constraint_matches(
    go_build: &Option<Arc<str>>,
    plus_build: &[Arc<str>],
    ctx: &BuildContext,
) -> bool {
    let ok = |tag: &str| tag_satisfied(tag, ctx);

    if let Some(line) = go_build {
        return match encore_goparser::constraint::parse(line) {
            Ok(expr) => expr.eval(ok),
            Err(_) => false,
        };
    }
    // Legacy lines AND together.
    plus_build
        .iter()
        .all(|line| match encore_goparser::constraint::parse(line) {
            Ok(expr) => expr.eval(ok),
            Err(_) => false,
        })
}

/// Whether one build tag is satisfied by the target: goos, goarch, `unix`,
/// the always-on toolchain tags, `go1.N` version tags (a current toolchain is
/// assumed), and the caller's extra tags.
fn tag_satisfied(tag: &str, ctx: &BuildContext) -> bool {
    if os_matches(tag, ctx) || tag == &*ctx.goarch {
        return true;
    }
    if tag == "unix" {
        return UNIX_OS.contains(&&*ctx.goos);
    }
    // The compiler and cgo are how Encore builds.
    if tag == "gc" || tag == "cgo" {
        return true;
    }
    // Version tags: the toolchain's, or a current toolchain's when unknown.
    if tag.starts_with("go1") {
        return ctx.release_tags.is_empty() || ctx.release_tags.iter().any(|t| **t == *tag);
    }
    ctx.tags.iter().any(|t| **t == *tag)
}

/// GOOS values, per go/build's syslist.
const KNOWN_OS: &[&str] = &[
    "aix",
    "android",
    "darwin",
    "dragonfly",
    "freebsd",
    "hurd",
    "illumos",
    "ios",
    "js",
    "linux",
    "nacl",
    "netbsd",
    "openbsd",
    "plan9",
    "solaris",
    "wasip1",
    "windows",
    "zos",
];

/// GOOS values for which the `unix` build tag is satisfied.
const UNIX_OS: &[&str] = &[
    "aix",
    "android",
    "darwin",
    "dragonfly",
    "freebsd",
    "hurd",
    "illumos",
    "ios",
    "linux",
    "netbsd",
    "openbsd",
    "solaris",
];

/// GOARCH values, per go/build's syslist.
const KNOWN_ARCH: &[&str] = &[
    "386",
    "amd64",
    "amd64p32",
    "arm",
    "arm64",
    "arm64be",
    "armbe",
    "loong64",
    "mips",
    "mips64",
    "mips64le",
    "mips64p32",
    "mips64p32le",
    "mipsle",
    "ppc",
    "ppc64",
    "ppc64le",
    "riscv",
    "riscv64",
    "s390",
    "s390x",
    "sparc",
    "sparc64",
    "wasm",
];

/// The file name of a '/'-separated path.
fn file_name(path: &str) -> Option<&str> {
    path.rsplit('/').next()
}

/// The parent directory of a '/'-separated path (empty for a bare name).
fn parent_dir(path: &str) -> &str {
    match path.rfind('/') {
        Some(i) => &path[..i],
        None => "",
    }
}
