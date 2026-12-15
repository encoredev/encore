//! The TypeScript edges of the service import closure (see [`crate::deps`]).
//!
//! TypeScript compiles file by file, so the edges are file-granular: a file
//! depends on every workspace file its imports, re-exports and dynamic imports
//! resolve to (through [`crate::ts_workspace::WorkspaceResolver`]), and on the
//! `package.json` and `tsconfig.json` that govern it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use encore_tstypes::ModuleOrigin;
use encore_tstypes::items::Reexport;

use crate::Db;
use crate::queries::{FileRole, SourceFile, Workspace, file_index, files_by_id};

/// The workspace files a TypeScript file directly depends on (see
/// [`crate::deps::direct_deps`]). `None` when the workspace has no TypeScript
/// mirror.
///
/// Reads the file's item tree, which carries no bodies and no positions, so a
/// body edit that leaves its imports alone backdates before this re-runs.
#[salsa::tracked(returns(ref))]
pub fn ts_direct_deps(db: &dyn Db, ws: Workspace, file: SourceFile) -> Option<Vec<SourceFile>> {
    let tsws = ws.ts(db)?;
    let module = crate::ts_workspace::app_module(db, tsws, file)?;
    let items = encore_tstypes::module_items(db, module);
    let reexports = items.reexports.iter().map(|r| match r {
        Reexport::Named { specifier, .. }
        | Reexport::Star { specifier }
        | Reexport::StarAs { specifier, .. } => specifier.clone(),
    });
    let specifiers = items
        .imports
        .iter()
        .map(|i| i.specifier.clone())
        .chain(reexports)
        .chain(items.dynamic_imports.iter().cloned());

    let mut ids: BTreeSet<u32> = BTreeSet::new();
    for specifier in specifiers {
        match encore_tstypes::resolve_module(db, tsws, module, specifier.clone()) {
            Some(target) => {
                if let ModuleOrigin::App(sf) = target.origin(db) {
                    ids.insert(sf.file_id(db));
                }
            }
            None => {
                // A workspace package whose entry is not a source file the
                // workspace holds (build output, an unusual layout): depend on
                // all of its sources rather than on none of them.
                if let Some(dir) = workspace_package_dir(db, ws, &specifier) {
                    ids.extend(workspace_package_sources(db, ws, dir.to_owned()));
                }
            }
        }
    }
    ids.remove(&file.file_id(db));

    let by_id = files_by_id(db, ws);
    let mut deps: Vec<SourceFile> = ids.iter().filter_map(|id| by_id.get(id).copied()).collect();
    let index = file_index(db, ws);
    for name in ["package.json", "tsconfig.json"] {
        if let Some(config) = nearest(index, file.path(db), name) {
            deps.push(config);
        }
    }
    Some(deps)
}

/// The workspace file named `name` in the directory of `path` or the nearest
/// directory above it.
fn nearest(index: &BTreeMap<String, SourceFile>, path: &str, name: &str) -> Option<SourceFile> {
    Path::new(path).ancestors().skip(1).find_map(|dir| {
        index
            .get(dir.join(name).to_string_lossy().as_ref())
            .copied()
    })
}

/// The packages the workspace's `package.json`s declare: name → directory.
#[salsa::tracked(returns(ref))]
pub fn workspace_packages(db: &dyn Db, ws: Workspace) -> BTreeMap<String, String> {
    ws.files(db)
        .iter()
        .filter(|f| f.role(db) == FileRole::PackageJson)
        .filter_map(|f| crate::ts_workspace::parse_package(Path::new(f.path(db)), f.text(db)))
        .map(|pkg| (pkg.name, pkg.dir.to_string_lossy().into_owned()))
        .collect()
}

/// The directory of the workspace package a bare specifier names.
fn workspace_package_dir<'db>(db: &'db dyn Db, ws: Workspace, specifier: &str) -> Option<&'db str> {
    workspace_packages(db, ws)
        .iter()
        .filter(|(name, _)| {
            specifier == name.as_str()
                || specifier
                    .strip_prefix(name.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|(name, _)| name.len())
        .map(|(_, dir)| dir.as_str())
}

/// Files to watch when an entry point doesn't resolve. Share the scan across
/// importers and subpaths of the same package. Only changes to the workspace
/// file set need to invalidate it.
#[salsa::tracked(returns(ref))]
fn workspace_package_sources(db: &dyn Db, ws: Workspace, dir: String) -> Vec<u32> {
    ws.files(db)
        .iter()
        .filter(|f| f.role(db) == FileRole::TypeScript && Path::new(f.path(db)).starts_with(&dir))
        .map(|f| f.file_id(db))
        .collect()
}

/// The npm packages the app's TypeScript imports by name that the workspace
/// cannot resolve (installed packages, and local ones not yet part of the
/// workspace) — how the session notices the first import of a local package.
#[salsa::tracked(returns(ref))]
pub fn unresolved_packages(db: &dyn Db, ws: Workspace) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let Some(tsws) = ws.ts(db) else {
        return out;
    };
    for &file in ws.files(db) {
        if file.role(db) != FileRole::TypeScript {
            continue;
        }
        let Some(module) = crate::ts_workspace::app_module(db, tsws, file) else {
            continue;
        };
        let items = encore_tstypes::module_items(db, module);
        let reexports = items.reexports.iter().map(|r| match r {
            Reexport::Named { specifier, .. }
            | Reexport::Star { specifier }
            | Reexport::StarAs { specifier, .. } => specifier,
        });
        let specifiers = items
            .imports
            .iter()
            .map(|i| &i.specifier)
            .chain(reexports)
            .chain(items.dynamic_imports.iter());
        for specifier in specifiers {
            let bare = !specifier.starts_with('.') && !specifier.starts_with('/');
            if bare && encore_tstypes::resolve_module(db, tsws, module, specifier.clone()).is_none()
            {
                out.insert(package_name(specifier).to_string());
            }
        }
    }
    out
}

/// The package a bare specifier names: `@scope/name` or `name`, without a
/// subpath.
fn package_name(specifier: &str) -> &str {
    let mut parts = specifier.splitn(3, '/');
    let first = parts.next().unwrap_or("");
    let end = if first.starts_with('@') {
        parts.next().map(|second| first.len() + 1 + second.len())
    } else {
        None
    };
    &specifier[..end.unwrap_or(first.len())]
}
