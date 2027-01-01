//! Cargo packages, the Rust module tree, and the Rust edges of the service
//! import closure (see [`crate::deps`]).
//!
//! A Cargo package is compiled as a unit — its library and binary crates,
//! each a module tree grown from a crate root by `mod name;` declarations — so
//! the edges are package-granular, like Go's: a file depends on every file of
//! its package, on its `Cargo.toml`, and on the library of each package it
//! depends on by path (directly or through the workspace).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::Db;
use crate::discover::normalize;
use crate::queries::{FileRole, SourceFile, StructuralModule, Workspace, file_index, structure};

/// A Cargo package of the workspace.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct Package {
    /// The `Cargo.toml`'s path.
    pub manifest: String,
    pub dir: String,
    /// The package's name as code refers to it (`-` as `_`).
    pub crate_name: String,
    /// The library crate's root file, if the package has one.
    pub lib_root: Option<String>,
    /// Every crate root: the library's, each binary's, and the build script's.
    pub roots: Vec<String>,
    /// The packages depended on by path (or through the workspace), as the
    /// names code refers to them by, each with its package directory — or,
    /// for a workspace dependency, just the name to find it by.
    pub deps: Vec<(String, Option<String>)>,
}

/// Cargo discovers binaries at `src/bin/name.rs` and `src/bin/name/main.rs`.
/// Group them once in file-index order, independent of manifest contents.
#[salsa::tracked(returns(ref))]
fn binary_roots(db: &dyn Db, ws: Workspace) -> HashMap<PathBuf, Vec<SourceFile>> {
    let mut roots = HashMap::<PathBuf, Vec<SourceFile>>::new();
    for (path, &file) in file_index(db, ws) {
        let path = Path::new(path);
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let Some(parent) = path.parent() else {
            continue;
        };
        let bin = if parent.ends_with("src/bin") {
            parent
        } else if path.file_name().is_some_and(|name| name == "main.rs")
            && let Some(bin) = parent.parent()
            && bin.ends_with("src/bin")
        {
            bin
        } else {
            continue;
        };
        roots.entry(bin.to_owned()).or_default().push(file);
    }
    roots
}

/// A change in the file set can add a crate root without changing any
/// manifest. Reuse each manifest's parse independently of root discovery.
#[salsa::tracked(returns(ref))]
fn cargo_manifest(db: &dyn Db, file: SourceFile) -> Option<toml::Table> {
    file.text(db).parse().ok()
}

/// The workspace's Cargo packages, from its `Cargo.toml`s (a virtual
/// workspace manifest declares no package).
#[salsa::tracked(returns(ref))]
pub fn rs_packages(db: &dyn Db, ws: Workspace) -> Vec<Package> {
    let index = file_index(db, ws);
    let mut out = Vec::new();
    for &manifest in ws.files(db) {
        if manifest.role(db) != FileRole::CargoToml {
            continue;
        }
        let Some(toml) = cargo_manifest(db, manifest) else {
            continue;
        };
        let Some(package) = toml.get("package").and_then(|p| p.as_table()) else {
            continue;
        };
        let Some(name) = package.get("name").and_then(|n| n.as_str()) else {
            continue;
        };
        let dir = Path::new(manifest.path(db))
            .parent()
            .unwrap_or(Path::new(""));
        let exists = |p: &Path| index.contains_key(p.to_string_lossy().as_ref());
        let rel = |p: &str| normalize(&dir.join(p));

        let lib_root = match toml
            .get("lib")
            .and_then(|l| l.get("path"))
            .and_then(|p| p.as_str())
        {
            Some(path) => Some(rel(path)),
            None => Some(rel("src/lib.rs")).filter(|p| exists(p)),
        };
        let mut roots: Vec<PathBuf> = lib_root.iter().cloned().collect();
        let bins: Vec<&str> = toml
            .get("bin")
            .and_then(|b| b.as_array())
            .into_iter()
            .flatten()
            .filter_map(|b| b.get("path").and_then(|p| p.as_str()))
            .collect();
        if bins.is_empty() {
            roots.extend(Some(rel("src/main.rs")).filter(|p| exists(p)));
        } else {
            roots.extend(bins.into_iter().map(rel));
        }
        if let Some(bins) = binary_roots(db, ws).get(&dir.join("src/bin")) {
            roots.extend(bins.iter().map(|file| PathBuf::from(file.path(db))));
        }
        let build = package
            .get("build")
            .and_then(|b| b.as_str())
            .unwrap_or("build.rs");
        roots.extend(Some(rel(build)).filter(|p| exists(p)));

        let mut deps = Vec::new();
        let mut tables: Vec<&toml::Table> = Vec::new();
        for field in ["dependencies", "dev-dependencies", "build-dependencies"] {
            tables.extend(toml.get(field).and_then(|d| d.as_table()));
        }
        if let Some(targets) = toml.get("target").and_then(|t| t.as_table()) {
            for target in targets.values() {
                for field in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    tables.extend(target.get(field).and_then(|d| d.as_table()));
                }
            }
        }
        for table in tables {
            for (key, spec) in table {
                let name = key.replace('-', "_");
                if let Some(path) = spec.get("path").and_then(|p| p.as_str()) {
                    deps.push((name, Some(rel(path).to_string_lossy().into_owned())));
                } else if spec.get("workspace").and_then(|w| w.as_bool()) == Some(true) {
                    // Resolved by name among the workspace's packages.
                    let real = spec.get("package").and_then(|p| p.as_str()).unwrap_or(key);
                    deps.push((real.replace('-', "_"), None));
                }
            }
        }

        out.push(Package {
            manifest: manifest.path(db).clone(),
            dir: dir.to_string_lossy().into_owned(),
            crate_name: toml
                .get("lib")
                .and_then(|l| l.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or(name)
                .replace('-', "_"),
            lib_root: lib_root.map(|p| p.to_string_lossy().into_owned()),
            roots: roots
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            deps,
        });
    }
    out
}

/// Where a Rust file sits: the crate root it is compiled from, and its module
/// path within that crate.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct ModuleLoc {
    pub root: String,
    pub module: Vec<String>,
}

/// The module trees of every crate of the workspace's packages.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::Update)]
pub struct ModuleTree {
    /// File path → where it sits (the first crate that reaches it).
    pub files: BTreeMap<String, ModuleLoc>,
    /// (crate root, module path) → file path.
    pub modules: BTreeMap<(String, Vec<String>), String>,
}

/// Grows each crate's module tree from its root, following `mod name;`
/// declarations (and `#[path]`s) to the files they name.
#[salsa::tracked(returns(ref))]
pub fn rs_module_tree(db: &dyn Db, ws: Workspace) -> ModuleTree {
    let index = file_index(db, ws);
    let mut tree = ModuleTree::default();
    for package in rs_packages(db, ws) {
        for root in &package.roots {
            let mut queue = vec![(root.clone(), Vec::<String>::new())];
            while let Some((path, module)) = queue.pop() {
                if tree.modules.contains_key(&(root.clone(), module.clone())) {
                    continue;
                }
                let Some(&file) = index.get(&path) else {
                    continue;
                };
                tree.modules
                    .insert((root.clone(), module.clone()), path.clone());
                tree.files.entry(path.clone()).or_insert(ModuleLoc {
                    root: root.clone(),
                    module: module.clone(),
                });
                let Some(StructuralModule::Rs(parsed)) = structure(db, file) else {
                    continue;
                };
                let file_path = Path::new(&path);
                let dir = file_path.parent().unwrap_or(Path::new(""));
                // A crate root or `mod.rs` holds its children beside it; any
                // other `name.rs` holds them in `name/`.
                let owns_dir =
                    *path == **root || file_path.file_name().is_some_and(|n| n == "mod.rs");
                let base = if owns_dir {
                    dir.to_path_buf()
                } else {
                    dir.join(file_path.file_stem().unwrap_or_default())
                };
                for decl in parsed.mod_decls() {
                    let mut child = module.clone();
                    child.extend(decl.inline.iter().cloned());
                    child.push(decl.name.clone());
                    let mut nested = base.clone();
                    nested.extend(&decl.inline);
                    let candidates = match &decl.path {
                        Some(p) => vec![normalize(&dir.join(decl.inline.join("/")).join(p))],
                        None => vec![
                            nested.join(format!("{}.rs", decl.name)),
                            nested.join(&decl.name).join("mod.rs"),
                        ],
                    };
                    let found = candidates
                        .into_iter()
                        .map(|c| c.to_string_lossy().into_owned())
                        .find(|c| index.contains_key(c));
                    if let Some(found) = found {
                        queue.push((found, child));
                    }
                }
            }
        }
    }
    tree
}

/// The service walk needs a package for every Rust file. Index directories
/// once so finding an owner doesn't scan all packages for each file.
#[salsa::tracked(returns(ref))]
fn package_dirs(db: &dyn Db, ws: Workspace) -> HashMap<PathBuf, usize> {
    rs_packages(db, ws)
        .iter()
        .enumerate()
        .map(|(i, package)| (PathBuf::from(&package.dir), i))
        .collect()
}

/// The workspace package holding `path`: the deepest whose directory contains
/// it.
pub fn package_of<'db>(db: &'db dyn Db, ws: Workspace, path: &str) -> Option<&'db Package> {
    let dirs = package_dirs(db, ws);
    let &i = Path::new(path).ancestors().find_map(|dir| dirs.get(dir))?;
    Some(&rs_packages(db, ws)[i])
}

/// The package a dependency of `package` names.
pub fn dependency<'db>(
    db: &'db dyn Db,
    ws: Workspace,
    package: &Package,
    name: &str,
) -> Option<&'db Package> {
    let (_, dir) = package.deps.iter().find(|(n, _)| n == name)?;
    let packages = rs_packages(db, ws);
    match dir {
        Some(dir) => packages.iter().find(|p| p.dir == *dir),
        None => packages.iter().find(|p| p.crate_name == name),
    }
}

/// The workspace files a Rust file directly depends on (see
/// [`crate::deps::direct_deps`]): every file of its package, its
/// `Cargo.toml`, and each path dependency's library and `Cargo.toml`. A file
/// in no package is compiled into nothing, and depends on nothing.
#[salsa::tracked(returns(ref))]
pub fn rs_direct_deps(db: &dyn Db, ws: Workspace, file: SourceFile) -> Option<Vec<SourceFile>> {
    let Some(package) = package_of(db, ws, file.path(db)) else {
        return Some(Vec::new());
    };
    let tree = rs_module_tree(db, ws);
    let index = file_index(db, ws);
    let mut paths: BTreeSet<&str> = BTreeSet::new();
    paths.insert(&package.manifest);
    for (path, loc) in &tree.files {
        if package.roots.contains(&loc.root) {
            paths.insert(path);
        }
    }
    for (name, _) in &package.deps {
        let Some(dep) = dependency(db, ws, package, name) else {
            continue;
        };
        paths.insert(&dep.manifest);
        if let Some(lib) = &dep.lib_root {
            for (path, loc) in &tree.files {
                if loc.root == *lib {
                    paths.insert(path);
                }
            }
        }
    }
    let mut deps: Vec<SourceFile> = paths
        .into_iter()
        .filter(|p| *p != file.path(db))
        .filter_map(|p| index.get(p).copied())
        .collect();
    deps.sort_by_key(|f| f.file_id(db));
    Some(deps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Database, FileInput, build_workspace};

    #[test]
    fn binary_roots_follow_the_file_set_and_keep_index_order() {
        use crate::testing::{assert_query_not_run, assert_query_ran, native_path};
        use salsa::Setter;

        let mut db = Database::with_event_log();
        let manifest = |name| format!("[package]\nname = \"{name}\"\n");
        let ws = build_workspace(
            &mut db,
            vec![
                FileInput::new(
                    native_path("app/Cargo.toml"),
                    manifest("app"),
                    FileRole::CargoToml,
                ),
                FileInput::new(
                    native_path("lib/Cargo.toml"),
                    manifest("lib"),
                    FileRole::CargoToml,
                ),
                FileInput::rust(native_path("lib/src/bin/other.rs"), ""),
                FileInput::rust(native_path("app/src/bin/z.rs"), ""),
                FileInput::rust(native_path("app/src/bin/tool/helper.rs"), ""),
                FileInput::rust(native_path("app/src/bin/deep/sub/main.rs"), ""),
                FileInput::rust(native_path("app/examples/bin/main.rs"), ""),
                FileInput::rust(native_path("app/src/bin/tool/main.rs"), ""),
            ],
        );
        let packages = rs_packages(&db, ws);
        let z = native_path("app/src/bin/z.rs");
        let tool = native_path("app/src/bin/tool/main.rs");
        assert_eq!(packages[0].roots, [tool.clone(), z.clone()]);
        assert_eq!(packages[1].roots, [native_path("lib/src/bin/other.rs")]);
        assert_query_ran(&db, binary_roots, ws, &db.take_events());

        let mut files = ws.files(&db).clone();
        files[0].set_text(&mut db).to(manifest("renamed"));
        assert_eq!(rs_packages(&db, ws)[0].crate_name, "renamed");
        let events = db.take_events();
        assert_query_not_run(&db, binary_roots, ws, &events);
        assert_query_ran(&db, cargo_manifest, files[0], &events);
        assert_query_not_run(&db, cargo_manifest, files[1], &events);

        let nested = files.pop().unwrap();
        ws.set_files(&mut db).to(files.clone());
        assert_eq!(rs_packages(&db, ws)[0].roots, [z.as_str()]);
        let events = db.take_events();
        assert_query_ran(&db, binary_roots, ws, &events);
        assert_query_not_run(&db, cargo_manifest, files[0], &events);
        files.push(nested);
        ws.set_files(&mut db).to(files);
        assert_eq!(rs_packages(&db, ws)[0].roots, [tool, z]);
    }

    #[test]
    fn package_lookup_tracks_the_deepest_manifest() {
        use salsa::Setter;

        let mut db = Database::new();
        let manifest = |dir: &str, name: &str| {
            FileInput::new(
                format!("{dir}/Cargo.toml"),
                format!("[package]\nname = \"{name}\"\n"),
                FileRole::CargoToml,
            )
        };
        let ws = build_workspace(
            &mut db,
            vec![manifest("app", "outer"), manifest("app/lib", "inner")],
        );
        let owner = |db: &Database, path| package_of(db, ws, path).map(|p| p.crate_name.clone());
        assert_eq!(owner(&db, "app/lib/src/lib.rs").unwrap(), "inner");
        assert_eq!(owner(&db, "app/library/src/lib.rs").unwrap(), "outer");
        assert_eq!(owner(&db, "other/src/lib.rs"), None);

        let nested = ws.files(&db)[1];
        nested.set_text(&mut db).to("[workspace]".to_string());
        assert_eq!(owner(&db, "app/lib/src/lib.rs").unwrap(), "outer");
    }

    /// A package's default crate roots are found under the workspace's own
    /// spelling of their paths: `\`-separated on Windows.
    #[test]
    fn default_crate_roots_resolve_native_paths() {
        let path = |parts: &[&str]| {
            let path: PathBuf = parts.iter().collect();
            path.to_string_lossy().into_owned()
        };
        let mut db = Database::new();
        let ws = build_workspace(
            &mut db,
            vec![
                FileInput::new(
                    path(&["app", "Cargo.toml"]),
                    "[package]\nname = \"app\"\nversion = \"0.0.0\"\n",
                    FileRole::CargoToml,
                ),
                FileInput::rust(path(&["app", "src", "lib.rs"]), "mod models;"),
                FileInput::rust(path(&["app", "src", "models.rs"]), ""),
                FileInput::rust(path(&["app", "src", "main.rs"]), "mod cli;"),
                FileInput::rust(path(&["app", "src", "cli.rs"]), ""),
            ],
        );
        let lib = path(&["app", "src", "lib.rs"]);
        let main = path(&["app", "src", "main.rs"]);
        let tree = rs_module_tree(&db, ws);
        assert_eq!(
            tree.modules.get(&(lib, vec!["models".to_string()])),
            Some(&path(&["app", "src", "models.rs"])),
        );
        assert_eq!(
            tree.modules.get(&(main, vec!["cli".to_string()])),
            Some(&path(&["app", "src", "cli.rs"])),
        );
    }
}
