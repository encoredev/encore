//! Name resolution: imports, file scopes, and what a reference denotes.
//!
//! The centerpiece is [`resolve_name`] / [`resolve_qualified`] — the sound
//! replacement for v2's `ResolvePkgLevelRef`. Three things distinguish it
//! from what it replaces:
//!
//! - **An import's name is a real answer, not a guess.** v2 resolved an
//!   un-aliased import's local name by parsing candidate packages and ranking
//!   by Levenshtein distance; here [`package_name`] reads the package clause
//!   (app packages) or the `go list` facts (dependencies).
//! - **Dot imports work.** v2 made them fatal; here a dot import merges the
//!   imported package's scope into the file's, at the right precedence
//!   (package scope shadows file scope, which shadows the universe).
//! - **The test package variants resolve correctly.** An external test
//!   package (`foo_test`) importing `foo` resolves to the `Test` variant —
//!   the package as its tests see it — never to a merged scope.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::defs::{Def, PackageScope, package_scope};
use crate::file::{GoFile, file_header};
use crate::input::GoWorkspace;
use crate::pkg::{Package, PkgVariant, app_packages};

/// A file's imports, resolved to usable names.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct FileImports {
    /// Local name → import path: the explicit alias, or the imported
    /// package's own name.
    pub by_name: BTreeMap<Arc<str>, Arc<str>>,
    /// Dot-imported package paths, whose exported names join the file scope.
    pub dot: Vec<Arc<str>>,
    /// Blank (`_`) imports: side effects only, nothing refers to them.
    pub blank: Vec<Arc<str>>,
}

/// The imports of one file, keyed by the name they are referred to by.
///
/// Depends on the file's header and — for un-aliased imports — each imported
/// package's *name*, which is a `#[tracked]` field: adding a file to an
/// imported package does not re-run this; renaming its package clause does.
#[salsa::tracked(returns(ref))]
pub fn file_imports<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    f: GoFile<'db>,
) -> FileImports {
    let mut out = FileImports {
        by_name: BTreeMap::new(),
        dot: Vec::new(),
        blank: Vec::new(),
    };
    let Some(header) = file_header(db, f) else {
        return out;
    };

    for import in &header.imports {
        match import.alias.as_deref() {
            Some(".") => out.dot.push(import.path.clone()),
            Some("_") => out.blank.push(import.path.clone()),
            Some(alias) => {
                out.by_name.insert(Arc::from(alias), import.path.clone());
            }
            None => {
                let name = package_name(db, ws, import.path.clone())
                    // A package this workspace cannot see (no `go list` entry
                    // yet, or a module outside the index): Go's naming
                    // convention makes the last path segment the overwhelming
                    // default, and resolving *something* beats dropping the
                    // import.
                    .unwrap_or_else(|| Arc::from(last_segment(&import.path)));
                out.by_name.insert(name, import.path.clone());
            }
        }
    }
    out
}

/// The name in a package's package clause — the name an un-aliased import of
/// it is referred to by.
#[salsa::tracked]
pub fn package_name(
    db: &dyn salsa::Database,
    ws: GoWorkspace,
    import_path: Arc<str>,
) -> Option<Arc<str>> {
    // The clause, via the Package's tracked field — an app package's, or a
    // dependency's as its facts or its first file name it. A package with
    // no name to read has none: the caller's fallback names it instead.
    package_by_path(db, ws, import_path, PkgVariant::Normal)
        .map(|pkg| pkg.name(db).clone())
        .filter(|name| !name.is_empty())
}

/// Keep the original directory order for callers of `app_packages`. It
/// usually already matches import order, but nested modules can change it.
/// A stable sort preserves the first match for duplicate paths.
#[salsa::tracked(returns(ref))]
fn packages_by_path<'db>(db: &'db dyn salsa::Database, ws: GoWorkspace) -> Vec<Package<'db>> {
    let mut packages = app_packages(db, ws).clone();
    packages.sort_by(|a, b| a.import_path(db).cmp(b.import_path(db)));
    packages
}

/// The package an import path denotes, in the requested variant.
///
/// App packages come from [`app_packages`]; dependencies are materialized on
/// demand in [`crate::pkg::dep_package`]. `None` when nothing provides the
/// path.
#[salsa::tracked]
pub fn package_by_path<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    import_path: Arc<str>,
    variant: PkgVariant,
) -> Option<Package<'db>> {
    if is_app_import(db, ws, &import_path) {
        let packages = packages_by_path(db, ws);
        let start = packages.partition_point(|p| *p.import_path(db) < import_path);
        return packages[start..]
            .iter()
            .take_while(|p| *p.import_path(db) == import_path)
            .find(|p| p.variant(db) == variant)
            .copied();
    }
    crate::pkg::dep_package(db, ws, import_path)
}

/// Whether an import path is in one of the app's own modules.
///
/// Go puts an import in the module with the longest path it is in, so an
/// app module only claims the paths no longer module does: an app that
/// `replace`s `example.com/m` with a local directory (or has a `go.mod`
/// declaring it in its tree) does not thereby own `example.com/m/v2`'s
/// packages. The longer modules are the build list's, and the packages
/// known outright, which are never the app's (`go list` leaves those out,
/// and the runtime modules are walked from the installation); a build list
/// module with an app module's own path (the main module is in the build
/// list) leaves the path the app's.
pub fn is_app_import(db: &dyn salsa::Database, ws: GoWorkspace, import_path: &str) -> bool {
    let Some(app) = ws
        .modules(db)
        .iter()
        .filter(|m| in_module(import_path, &m.path))
        .map(|m| m.path.len())
        .max()
    else {
        return false;
    };
    let toolchain = ws.toolchain(db);
    if toolchain.packages(db).contains_key(import_path) {
        return false;
    }
    !toolchain
        .modules(db)
        .modules()
        .iter()
        .any(|m| m.path.len() > app && in_module(import_path, &m.path))
}

/// Whether `import_path` is `module`'s path or a path below it.
fn in_module(import_path: &str, module: &str) -> bool {
    import_path
        .strip_prefix(module)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// What one file can see: its package's scope, its imports, and its dot
/// imports' scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileScope<'db> {
    /// The names declared at package scope.
    pub pkg_scope: PackageScope<'db>,
    /// Import name → path.
    pub imports: BTreeMap<Arc<str>, Arc<str>>,
    /// Names contributed by dot imports (exported names only).
    pub dot: BTreeMap<Arc<str>, Def<'db>>,
}

// SAFETY: Standard hand-written `Update`: overwrite `*old` and report change
// via `PartialEq`. Contents compare by value (`Def` by id) with no interior
// references into old revisions; spelled out by hand because the blanket
// impls cannot see through the maps' `Arc<str>` keys.
unsafe impl salsa::Update for FileScope<'_> {
    unsafe fn maybe_update(old_pointer: *mut Self, new_value: Self) -> bool {
        let old = unsafe { &mut *old_pointer };
        if *old == new_value {
            false
        } else {
            *old = new_value;
            true
        }
    }
}

/// The scope of one file of a package.
#[salsa::tracked(returns(ref))]
pub fn file_scope<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    pkg: Package<'db>,
    f: GoFile<'db>,
) -> FileScope<'db> {
    let imports = file_imports(db, ws, f);

    let mut dot = BTreeMap::new();
    for path in &imports.dot {
        if let Some(other) = resolve_import_target(db, ws, pkg, path.clone()) {
            for (name, &def) in package_scope(db, other).iter() {
                if is_exported(name) {
                    dot.entry(name.clone()).or_insert(def);
                }
            }
        }
    }

    FileScope {
        pkg_scope: package_scope(db, pkg).clone(),
        imports: imports.by_name.clone(),
        dot,
    }
}

/// What a name or qualified reference denotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution<'db> {
    /// A package-level declaration — possibly of another package, for a
    /// qualified or dot-imported reference.
    Def(Def<'db>),
    /// The name is an imported package's local name.
    Import(Package<'db>),
    /// A predeclared (universe) name: `int`, `error`, `len`, `true`, …
    Universe,
    /// Nothing this layer can see declares the name.
    Unresolved,
}

/// Resolves a bare name in a file's scope, per Go's actual nesting: package
/// scope, then file scope (imports and dot imports), then the universe.
pub fn resolve_name<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    pkg: Package<'db>,
    scope: &FileScope<'db>,
    name: &str,
) -> Resolution<'db> {
    if let Some(&def) = scope.pkg_scope.get(name) {
        return Resolution::Def(def);
    }
    if let Some(path) = scope.imports.get(name) {
        return match resolve_import_target(db, ws, pkg, path.clone()) {
            Some(target) => Resolution::Import(target),
            None => Resolution::Unresolved,
        };
    }
    if let Some(&def) = scope.dot.get(name) {
        return Resolution::Def(def);
    }
    if is_universe(name) {
        return Resolution::Universe;
    }
    Resolution::Unresolved
}

/// Resolves a qualified reference `pkg.Name` in a file's scope.
pub fn resolve_qualified<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    pkg: Package<'db>,
    scope: &FileScope<'db>,
    qualifier: &str,
    name: &str,
) -> Resolution<'db> {
    // A package-scope or dot-imported name shadows an import's name, in
    // which case `qualifier.name` is a field access, not a qualified ref.
    if scope.pkg_scope.contains_key(qualifier) || scope.dot.contains_key(qualifier) {
        return Resolution::Unresolved;
    }
    let Some(path) = scope.imports.get(qualifier) else {
        return Resolution::Unresolved;
    };
    let Some(target) = resolve_import_target(db, ws, pkg, path.clone()) else {
        return Resolution::Unresolved;
    };
    match package_scope(db, target).get(name) {
        Some(&def) => Resolution::Def(def),
        None => Resolution::Unresolved,
    }
}

/// The package an import from `from` resolves to. Go's one special case: an
/// external test package importing the package under test sees the `Test`
/// variant — the package as its tests see it.
fn resolve_import_target<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    from: Package<'db>,
    path: Arc<str>,
) -> Option<Package<'db>> {
    if from.variant(db) == PkgVariant::ExternalTest && *path == **from.import_path(db) {
        return package_by_path(db, ws, path.clone(), PkgVariant::Test)
            .or_else(|| package_by_path(db, ws, path, PkgVariant::Normal));
    }
    package_by_path(db, ws, path, PkgVariant::Normal)
}

/// The app packages `pkg` imports directly: the edges of the app's import
/// graph, for callers that need a package's compile-time closure (a
/// live-reload fingerprint, say). Dependencies — the stdlib and third-party
/// modules — are left out; they are not app sources.
///
/// Header-only, so it backdates under every body edit; an import edit re-runs
/// it for its own package alone. Sorted by import path, deduplicated.
#[salsa::tracked(returns(ref))]
pub fn package_imports<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    pkg: Package<'db>,
) -> Vec<Package<'db>> {
    let mut out = BTreeMap::new();
    for &f in pkg.files(db) {
        let Some(header) = file_header(db, f) else {
            continue;
        };
        for import in &header.imports {
            if !is_app_import(db, ws, &import.path) {
                continue;
            }
            if let Some(target) = resolve_import_target(db, ws, pkg, import.path.clone()) {
                out.insert(target.import_path(db).clone(), target);
            }
        }
    }
    out.into_values().collect()
}

/// The import paths the app's own files reference *outside* the app's
/// modules — everything that must resolve through the toolchain's dependency
/// index: stdlib, third-party modules, the runtime modules.
///
/// This is the session layer's signal for when to re-run `go list`: the
/// dependency closure can only grow through one of these appearing. Header-only
/// and span-free, so it backdates under every body edit; only an import edit
/// re-runs anything downstream. Returned by value (a small set) with exact
/// equality, sorted.
#[salsa::tracked]
pub fn external_import_paths(
    db: &dyn salsa::Database,
    ws: GoWorkspace,
) -> std::collections::BTreeSet<Arc<str>> {
    let mut out = std::collections::BTreeSet::new();
    for &sf in ws.files(db) {
        let file = GoFile::new(db, crate::file::FileOrigin::App(sf));
        let Some(header) = file_header(db, file) else {
            continue;
        };
        for import in &header.imports {
            let path = &import.path;
            // `import "C"` is cgo's pseudo-package, not a resolvable path.
            if &**path == "C" {
                continue;
            }
            if !is_app_import(db, ws, path) {
                out.insert(path.clone());
            }
        }
    }
    out
}

/// Whether a name is exported (starts with an upper-case letter).
fn is_exported(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_uppercase())
}

/// The last `/`-separated element of an import path.
fn last_segment(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Go's predeclared (universe scope) identifiers.
pub fn is_universe(name: &str) -> bool {
    matches!(
        name,
        // types
        "bool" | "byte" | "complex64" | "complex128" | "error" | "float32" | "float64"
            | "int" | "int8" | "int16" | "int32" | "int64" | "rune" | "string"
            | "uint" | "uint8" | "uint16" | "uint32" | "uint64" | "uintptr"
            | "any" | "comparable"
            // constants
            | "true" | "false" | "iota"
            // zero value
            | "nil"
            // functions
            | "append" | "cap" | "clear" | "close" | "complex" | "copy" | "delete"
            | "imag" | "len" | "make" | "max" | "min" | "new" | "panic" | "print"
            | "println" | "real" | "recover"
    )
}
