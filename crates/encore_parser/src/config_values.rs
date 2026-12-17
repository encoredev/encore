//! App configs' values, as salsa inputs and queries.
//!
//! A config's value is written in files beside its declaration (see
//! [`encore_appconfig::files`]). Reading them is filesystem access, which
//! queries don't do, so whatever owns the filesystem — the
//! [`ParseSession`](crate::session::ParseSession), or a caller of the hermetic
//! [`build_workspace`](crate::build_workspace) — lists the directories
//! [`config_dirs`] names and holds each config file found there as a
//! [`ConfigFile`] input on the workspace ([`refresh`]). A config's value for
//! a target, and what is wrong with its files, are tracked queries over those
//! inputs and the parsed declarations ([`config_value`], [`config_values`],
//! [`config_check`]): an edit to one config's file, or to the type declaring
//! it, recomputes that config alone.
//!
//! The layering and checking are `encore_appconfig`'s. A process that has no
//! session reads the same directories the same way ([`read_listing`]) and
//! resolves them with the same functions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use encore_appconfig::files::{
    self, Check, ConfigKey, ConfigResolution, Decl, Diagnostic, FoundFile, Listing, Resolution,
    ServiceDir, Target,
};

use crate::db::{Database, Db};
use crate::ir::{ConfigScope, Resource};
use crate::queries::{Workspace, app_manifest_file, app_metadata};
use crate::watch::{CompiledIgnore, IGNORE_FILE_NAMES, IgnoreFileContent, is_ignore_file};

/// A config file, as it was last read: one named like a config file in a
/// directory [`config_dirs`] names.
#[salsa::input]
pub struct ConfigFile {
    #[returns(ref)]
    pub path: String,
    /// What it holds, or why it could not be read.
    #[returns(ref)]
    pub text: Result<String, String>,
}

/// A config the app declares, as its values are resolved.
#[derive(Debug, Clone, PartialEq)]
pub struct DeclaredConfig {
    pub decl: Decl,
    /// The directory its files are in, absolute: its service's, or the app
    /// root's. `None` when that is not known.
    pub dir: Option<String>,
    /// Where its files are, relative to the app root.
    pub rel_dir: String,
}

/// The app root: where `encore.app.json` is, beside which the shared and global
/// configs' files are.
fn app_root(db: &dyn Db, ws: Workspace) -> Option<String> {
    let manifest = app_manifest_file(db, ws)?;
    let root = Path::new(manifest.path(db)).parent()?;
    Some(root.to_string_lossy().into_owned())
}

/// Every config the app declares with a schema, by key, each with where its
/// files are. A config whose type can't be described has no schema, and no
/// values to resolve; one a service declares outside every service is no
/// config of any.
#[salsa::tracked(returns(ref))]
pub fn declared_configs(db: &dyn Db, ws: Workspace) -> Vec<DeclaredConfig> {
    let root = app_root(db, ws);
    let metadata = app_metadata(db, ws);
    let mut out: BTreeMap<ConfigKey, DeclaredConfig> = BTreeMap::new();
    for info in &metadata.resources {
        let Resource::Config(config) = &info.resource else {
            continue;
        };
        let Some(schema) = config
            .json_schema
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
        else {
            continue;
        };
        let (service, dir) = match config.scope {
            ConfigScope::Service => {
                let Some(name) = &config.service_name else {
                    continue;
                };
                let dir = metadata
                    .services
                    .iter()
                    .find(|s| &s.name == name)
                    .map(|s| s.root_dir.clone())
                    .map(|dir| match &root {
                        Some(root) if dir.is_empty() => root.clone(),
                        _ => dir,
                    });
                (Some(name.clone()), dir)
            }
            ConfigScope::Shared | ConfigScope::Global => (None, root.clone()),
        };
        let rel_dir = match (&dir, &root) {
            (Some(dir), Some(root)) => Path::new(dir)
                .strip_prefix(root)
                .unwrap_or(Path::new(dir))
                .to_string_lossy()
                .into_owned(),
            (Some(dir), None) => dir.clone(),
            (None, _) => String::new(),
        };
        let key = ConfigKey {
            service,
            name: config.name.clone(),
        };
        out.insert(
            key.clone(),
            DeclaredConfig {
                decl: Decl { key, schema },
                dir,
                rel_dir,
            },
        );
    }
    out.into_values().collect()
}

/// The config `key`, if the app declares it. Its own query, so that a change
/// to another config's declaration leaves what reads this one alone.
#[salsa::tracked]
fn declared_config(db: &dyn Db, ws: Workspace, key: ConfigKey) -> Option<DeclaredConfig> {
    declared_configs(db, ws)
        .iter()
        .find(|c| c.decl.key == key)
        .cloned()
}

/// The directories config files are read from, sorted: the app root, and
/// each declared config's. Depends on the parse alone, not on the files.
#[salsa::tracked(returns(ref))]
pub fn config_dirs(db: &dyn Db, ws: Workspace) -> Vec<String> {
    let mut dirs: BTreeSet<String> = app_root(db, ws).into_iter().collect();
    dirs.extend(
        declared_configs(db, ws)
            .iter()
            .filter_map(|c| c.dir.clone()),
    );
    dirs.into_iter().collect()
}

/// The configs whose files are in `dir`.
#[salsa::tracked(returns(ref))]
fn declared_in(db: &dyn Db, ws: Workspace, dir: String) -> Vec<ConfigKey> {
    declared_configs(db, ws)
        .iter()
        .filter(|c| c.dir.as_deref() == Some(dir.as_str()))
        .map(|c| c.decl.key.clone())
        .collect()
}

/// The config files in `dir`, by path. Depends on which files there are,
/// not on what they hold.
#[salsa::tracked(returns(ref))]
fn files_in(db: &dyn Db, ws: Workspace, dir: String) -> Vec<ConfigFile> {
    ws.config_files(db)
        .iter()
        .copied()
        .filter(|f| Path::new(f.path(db)).parent() == Some(Path::new(&dir)))
        .collect()
}

/// The value of the config `key` for `target`, and what is wrong with its
/// files; `None` if the app declares no such config. Reads its own files
/// alone.
#[salsa::tracked(returns(ref))]
pub fn config_value(
    db: &dyn Db,
    ws: Workspace,
    key: ConfigKey,
    target: Target,
) -> Option<ConfigResolution> {
    let config = declared_config(db, ws, key)?;
    let mut found = Vec::new();
    if let Some(dir) = &config.dir {
        let listed = files_in(db, ws, dir.clone());
        let mine = files::named_for(
            listed.iter().map(|f| Path::new(f.path(db).as_str())),
            &config.decl.key,
        );
        for file in listed {
            if mine.contains(&Path::new(file.path(db).as_str())) {
                found.push(FoundFile {
                    path: PathBuf::from(file.path(db)),
                    text: file.text(db).clone(),
                });
            }
        }
    }
    let found: Vec<&FoundFile> = found.iter().collect();
    Some(files::resolve_config(
        &config.decl,
        Path::new(&config.rel_dir),
        &found,
        &target,
    ))
}

/// What is said of the config files in `dir` that are for no one config
/// declared there (see [`files::stray_files`]).
#[salsa::tracked(returns(ref))]
fn stray_files_in(db: &dyn Db, ws: Workspace, dir: String) -> Vec<Diagnostic> {
    let listed = files_in(db, ws, dir.clone());
    let declared = declared_in(db, ws, dir);
    let keys: Vec<&ConfigKey> = declared.iter().collect();
    files::stray_files(listed.iter().map(|f| Path::new(f.path(db).as_str())), &keys)
}

/// Every declared config's value for `target`, and what is wrong with the
/// config files: what [`files::resolve`] makes of the same files.
pub fn config_values(db: &dyn Db, ws: Workspace, target: Target) -> &Resolution {
    shared_config_values(db, ws, target)
}

/// Keep one immutable resolution per target so published revisions can
/// retain it without copying all the values, layers and source positions.
#[salsa::tracked(returns(ref))]
pub(crate) fn shared_config_values(db: &dyn Db, ws: Workspace, target: Target) -> Arc<Resolution> {
    let mut diagnostics = Vec::new();
    for dir in config_dirs(db, ws) {
        diagnostics.extend(stray_files_in(db, ws, dir.clone()).iter().cloned());
    }
    let mut configs = Vec::new();
    for config in declared_configs(db, ws) {
        if let Some(resolved) = config_value(db, ws, config.decl.key.clone(), target.clone()) {
            diagnostics.extend(resolved.diagnostics.iter().cloned());
            configs.push(resolved.config.clone());
        }
    }
    Arc::new(Resolution::new(configs, diagnostics))
}

/// What is wrong with the config files in every environment they could be
/// used in: what [`files::check`] makes of the same files.
#[salsa::tracked(returns(ref))]
pub fn config_check(db: &dyn Db, ws: Workspace) -> Check {
    let decls: Vec<Decl> = declared_configs(db, ws)
        .iter()
        .map(|c| c.decl.clone())
        .collect();
    let names = config_env_names(db, ws);
    files::check_with(&files::environments(names), &decls, |target| {
        config_values(db, ws, target.clone()).clone()
    })
}

/// The environment names the config files have `@<name>` overlays for
/// ([`files::env_names`]).
pub fn config_env_names(db: &dyn Db, ws: Workspace) -> Vec<String> {
    let decls: Vec<Decl> = declared_configs(db, ws)
        .iter()
        .map(|c| c.decl.clone())
        .collect();
    files::env_names(
        ws.config_files(db)
            .iter()
            .map(|f| Path::new(f.path(db).as_str())),
        &decls,
    )
}

/// Lists the directories [`config_dirs`] names — all of them, or those of
/// `only` — and sets what was found on `ws`: a file's text where it changed,
/// and the list where a file came or went, or a directory is no longer one.
/// One `ignored` says is ignored is left out, as [`files::list_dir`] says.
/// Returns whether anything changed.
pub fn refresh(
    db: &mut Database,
    ws: Workspace,
    only: Option<&BTreeSet<PathBuf>>,
    ignored: &dyn Fn(&Path) -> bool,
) -> bool {
    use salsa::Setter;

    let dirs: BTreeSet<PathBuf> = config_dirs(db, ws).iter().map(PathBuf::from).collect();
    let relisted: Vec<&PathBuf> = dirs
        .iter()
        .filter(|d| only.is_none_or(|only| only.contains(*d)))
        .collect();
    let mut found: BTreeMap<PathBuf, Result<String, String>> = BTreeMap::new();
    for dir in &relisted {
        for file in files::list_dir(dir, ignored) {
            found.insert(file.path, file.text);
        }
    }

    let mut changed = false;
    let mut kept: BTreeMap<PathBuf, ConfigFile> = BTreeMap::new();
    for file in ws.config_files(db).clone() {
        let path = PathBuf::from(file.path(db));
        let Some(dir) = path.parent() else {
            continue;
        };
        if !dirs.contains(dir) {
            changed = true;
            continue;
        }
        if !relisted.iter().any(|d| d.as_path() == dir) {
            kept.insert(path, file);
            continue;
        }
        match found.remove(&path) {
            Some(text) => {
                if *file.text(db) != text {
                    // What it gives back is the old text, not an error.
                    let _old = file.set_text(db).to(text);
                }
                kept.insert(path, file);
            }
            None => changed = true,
        }
    }
    for (path, text) in found {
        let file = ConfigFile::new(db, path.to_string_lossy().into_owned(), text);
        kept.insert(path, file);
        changed = true;
    }
    if changed {
        ws.set_config_files(db).to(kept.into_values().collect());
    }
    changed
}

/// The config files of the app at `app_root` for `decls`, read from disk as a
/// session lists them, for a process that has none: ignored as the app's
/// `.gitignore` and `.encoreignore` files in and above each directory say.
pub fn read_listing(app_root: &Path, services: &[ServiceDir], decls: &[Decl]) -> Listing {
    let mut entries: Vec<IgnoreFileContent> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let dirs = std::iter::once(app_root.to_path_buf()).chain(
        decls
            .iter()
            .filter_map(|d| files::config_dir(app_root, services, &d.key)),
    );
    for dir in dirs {
        let mut at = Some(dir.as_path());
        while let Some(here) = at.filter(|d| d.starts_with(app_root)) {
            for name in IGNORE_FILE_NAMES {
                let path = here.join(name);
                if !seen.insert(path.clone()) || !is_ignore_file(&path) {
                    continue;
                }
                if let Ok(text) = std::fs::read_to_string(&path) {
                    entries.push(IgnoreFileContent {
                        base_dir: here.to_string_lossy().into_owned(),
                        text,
                    });
                }
            }
            at = here.parent();
        }
    }
    let ignore = CompiledIgnore::build(&app_root.to_string_lossy(), &entries);
    Listing::read(app_root, services, decls, &|path| ignore.is_ignored(path))
}
