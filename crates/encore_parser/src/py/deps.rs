//! Python module resolution, and the Python edges of the service import
//! closure (see [`crate::deps`]).
//!
//! An absolute module path resolves against the workspace's import roots, to
//! `name.py` or `name/__init__.py`: first the importing file's service root —
//! a Python service runs from its root, so that is where its imports start —
//! then the roots above the file, nearest first, then every other root. The
//! roots are each `pyproject.toml`'s project directory (and its `src/` layout)
//! and the app root. A relative import resolves against the importing file's
//! package.
//!
//! Importing `a.b.c` also runs `a/__init__.py` and `a/b/__init__.py`, so those
//! are dependencies too; `from a.b import c` may import the submodule `c`.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use crate::Db;
use crate::deps::source_root_of;
use crate::queries::{
    FileRole, SourceFile, StructuralModule, Workspace, app_manifest_file, file_index, structure,
};

/// A resolved module: its own file, and the package `__init__.py`s importing
/// it runs on the way.
pub struct ResolvedModule {
    pub module: SourceFile,
    pub inits: Vec<SourceFile>,
}

/// The workspace's Python import roots, deepest first: each `pyproject.toml`'s
/// directory and its `src/` directory, and the app root.
#[salsa::tracked(returns(ref))]
pub fn py_roots(db: &dyn Db, ws: Workspace) -> Vec<String> {
    let mut roots: BTreeSet<PathBuf> = BTreeSet::new();
    for &f in ws.files(db) {
        if f.role(db) == FileRole::PyProject
            && let Some(dir) = Path::new(f.path(db)).parent()
        {
            roots.insert(dir.to_path_buf());
            roots.insert(dir.join("src"));
        }
    }
    if let Some(manifest) = app_manifest_file(db, ws)
        && let Some(dir) = Path::new(manifest.path(db)).parent()
    {
        roots.insert(dir.to_path_buf());
    }
    let mut roots: Vec<String> = roots
        .into_iter()
        .map(|r| r.to_string_lossy().into_owned())
        .collect();
    roots.sort_by_key(|r| std::cmp::Reverse(Path::new(r).components().count()));
    roots
}

/// Possible final components of absolute imports. A module named `a.b`
/// needs a `b.py` or `b/__init__.py` somewhere in the workspace. Most
/// standard library and third-party imports can skip every root this way.
/// A hit still needs the normal search to check the package and root order.
#[salsa::tracked(returns(ref))]
fn module_names(db: &dyn Db, ws: Workspace) -> HashSet<String> {
    let mut names = HashSet::new();
    for path in file_index(db, ws).keys() {
        let Some(stem) = path.strip_suffix(".py") else {
            continue;
        };
        let path = Path::new(stem);
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        names.insert(name.to_owned());
        if name == "__init__"
            && let Some(package) = path
                .parent()
                .and_then(Path::file_name)
                .and_then(|n| n.to_str())
        {
            names.insert(package.to_owned());
        }
    }
    names
}

/// Resolves the module `module` (dotted, as written) imported from `file`,
/// with `level` leading dots.
pub fn resolve_import(
    db: &dyn Db,
    ws: Workspace,
    file: SourceFile,
    level: u32,
    module: &str,
) -> Option<ResolvedModule> {
    if level == 0
        && let Some(name) = module.rsplit('.').find(|s| !s.is_empty())
        && !module_names(db, ws).contains(name)
    {
        return None;
    }
    let index = file_index(db, ws);
    let segments: Vec<&str> = module.split('.').filter(|s| !s.is_empty()).collect();
    let file_dir = Path::new(file.path(db)).parent()?;

    let resolve = |base: &Path| {
        let found = |path: PathBuf| index.get(path.to_string_lossy().as_ref()).copied();
        let mut path = base.to_path_buf();
        let mut inits = Vec::new();
        for (i, segment) in segments.iter().enumerate() {
            path.push(segment);
            if i + 1 < segments.len() {
                inits.extend(found(path.join("__init__.py")));
            }
        }
        let module_file = if segments.is_empty() {
            found(path.join("__init__.py"))
        } else {
            found(path.with_extension("py")).or_else(|| found(path.join("__init__.py")))
        };
        module_file.map(|module| ResolvedModule { module, inits })
    };

    if level > 0 {
        let mut base = file_dir;
        for _ in 1..level {
            base = base.parent()?;
        }
        return resolve(base);
    }

    // Try the service before looking up the workspace roots. Among those,
    // ancestors take precedence, nearest first, then the remaining roots.
    if let Some(root) = source_root_of(db, ws, file)
        && let Some(found) = resolve(Path::new(&root))
    {
        return Some(found);
    }
    let roots = py_roots(db, ws);
    let above = roots.iter().filter(|r| file_dir.starts_with(r));
    let others = roots.iter().filter(|r| !file_dir.starts_with(r));
    above.chain(others).find_map(|r| resolve(Path::new(r)))
}

/// Splits a written import specifier (`..db`, `app.db`) into its level (the
/// leading dots) and module path.
pub fn split_specifier(specifier: &str) -> (u32, &str) {
    let module = specifier.trim_start_matches('.');
    ((specifier.len() - module.len()) as u32, module)
}

/// The workspace files a Python file directly depends on (see
/// [`crate::deps::direct_deps`]): the modules its imports resolve to (and the
/// packages' `__init__.py`s on the way), and its project's `pyproject.toml`.
/// Reads the structural module, so it backdates on edits that leave the
/// imports alone.
#[salsa::tracked(returns(ref))]
pub fn py_direct_deps(db: &dyn Db, ws: Workspace, file: SourceFile) -> Option<Vec<SourceFile>> {
    let mut deps: BTreeSet<u32> = BTreeSet::new();
    let mut out: Vec<SourceFile> = Vec::new();
    let mut add = |f: SourceFile, out: &mut Vec<SourceFile>| {
        if f != file && deps.insert(f.file_id(db)) {
            out.push(f);
        }
    };
    if let Some(StructuralModule::Py(module)) = structure(db, file) {
        for import in module.imports() {
            if let Some(resolved) = resolve_import(db, ws, file, import.level, &import.module) {
                add(resolved.module, &mut out);
                resolved.inits.into_iter().for_each(|f| add(f, &mut out));
            }
            // `from pkg import sub` may import the submodule `sub`.
            for name in import.names.iter().filter(|n| *n != "*") {
                let submodule = if import.module.is_empty() {
                    name.clone()
                } else {
                    format!("{}.{name}", import.module)
                };
                if let Some(resolved) = resolve_import(db, ws, file, import.level, &submodule) {
                    add(resolved.module, &mut out);
                }
            }
        }
    }
    let index = file_index(db, ws);
    let project = Path::new(file.path(db))
        .ancestors()
        .skip(1)
        .find_map(|dir| {
            index
                .get(dir.join("pyproject.toml").to_string_lossy().as_ref())
                .copied()
        });
    if let Some(project) = project {
        add(project, &mut out);
    }
    out.sort_by_key(|f| f.file_id(db));
    Some(out)
}

/// The top-level names of the app's absolute imports that resolve to no
/// workspace module (installed packages, and local ones not yet part of the
/// workspace) — how the session notices the first import of a local package.
#[salsa::tracked(returns(ref))]
pub fn py_unresolved_modules(db: &dyn Db, ws: Workspace) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for &file in ws.files(db) {
        if file.role(db) != FileRole::Python {
            continue;
        }
        let Some(StructuralModule::Py(module)) = structure(db, file) else {
            continue;
        };
        for import in module.imports() {
            if import.level == 0
                && resolve_import(db, ws, file, 0, &import.module).is_none()
                && let Some(top) = import.module.split('.').next().filter(|t| !t.is_empty())
            {
                out.insert(top.to_string());
            }
        }
    }
    out
}
