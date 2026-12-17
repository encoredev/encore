//! The TypeScript semantic layer's inputs, mirrored from the workspace — the
//! TypeScript counterpart of [`crate::go_workspace`].
//!
//! `encore_tstypes` owns its own salsa inputs (its `SourceFile`s, the
//! `TsWorkspace`, the `Toolchain`), and inputs cannot be created inside tracked
//! queries — so the mirror is maintained here, by the same non-query code that
//! owns the parser's own inputs. Dual input, single writer: every write to a
//! TypeScript file's text goes through [`TsMirror`], so the two views cannot
//! desync. Mirrored files keep the parser's `file_id`.
//!
//! # Paths
//!
//! `encore_tstypes` names a file by a `/`-separated path, and takes it apart
//! at its `/`s: a module's directory, what a service's subtree holds, the
//! import an entry makes of a module. The parser names it as the platform
//! does, so on Windows by `C:\app\users\index.ts`. The mirror is where one
//! becomes the other: what it hands the semantic layer is a [`ts_path`], and
//! what comes back is a file's `file_id`, or, in the resolver, a path it
//! takes apart as the platform's again ([`native_path`]).
//!
//! # Module resolution
//!
//! `encore_tstypes` resolves specifiers through a
//! [`ModuleResolver`] seam. The mirror's
//! [`WorkspaceResolver`] answers from the workspace alone — its TypeScript
//! files, the `paths`/`baseUrl` of its `tsconfig.json`s, and the packages its
//! `package.json`s declare — never from the disk, so what resolves is exactly
//! what the session tracks. A specifier it cannot place in the workspace (an
//! installed package under `node_modules`) resolves to nothing: that is not app
//! source, and not part of any service's closure.
//!
//! The resolver is a snapshot of the file set and those config files. The seam
//! has no database access, so resolution cannot depend on them incrementally;
//! instead the mirror rebuilds the resolver whenever they change and swaps it
//! into the toolchain. Every resolution re-runs — cheaply — and those that come
//! out the same backdate.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use encore_tstypes::{FileLoader, Loader, ModuleResolver, Resolver, Toolchain, TsWorkspace};
use salsa::Setter;

use crate::Db;
use crate::discover::normalize;
use crate::queries::{FileRole, SourceFile};

/// The workspace path `path`, as the parser names it, as the TypeScript
/// semantic layer names it: `/`-separated. On Windows, its `\`s become `/`s;
/// elsewhere a `\` is a file name's own character, and the path is the same.
pub(crate) fn ts_path(path: &str) -> String {
    if cfg!(windows) {
        path.replace('\\', "/")
    } else {
        path.to_string()
    }
}

/// A `/`-separated path, or a relative one written with `/`s (an import
/// specifier, a `tsconfig.json`'s `paths`), as a path the platform takes
/// apart. Windows does at a `/` too, except in a verbatim path (`\\?\C:\…`),
/// which a canonical one is: so its `/`s become `\`s.
fn native_path(path: &str) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(path.replace('/', "\\"))
    } else {
        PathBuf::from(path)
    }
}

/// The semantic layer's module for the workspace's TypeScript file `file`.
pub(crate) fn app_module<'db>(
    db: &'db dyn Db,
    tsws: TsWorkspace,
    file: SourceFile,
) -> Option<encore_tstypes::TsModule<'db>> {
    encore_tstypes::app_module(db, tsws, Arc::from(ts_path(file.path(db))))
}

/// The mirror of the workspace's TypeScript view: the semantic layer's inputs,
/// and what keeps them in step with the parser's own.
pub struct TsMirror {
    pub ws: TsWorkspace,
    /// Workspace path → the mirrored input.
    files: BTreeMap<String, encore_tstypes::SourceFile>,
    /// What the current resolver was built from.
    snapshot: Snapshot,
}

/// The inputs a [`WorkspaceResolver`] is built from: the TypeScript file set
/// and every resolution-relevant config file's path and contents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Snapshot {
    files: Vec<String>,
    configs: Vec<(String, FileRole, String)>,
}

impl Snapshot {
    fn of(db: &dyn salsa::Database, source_files: &[SourceFile]) -> Snapshot {
        let mut snapshot = Snapshot::default();
        for &sf in source_files {
            match sf.role(db) {
                FileRole::TypeScript => snapshot.files.push(ts_path(sf.path(db))),
                role @ (FileRole::PackageJson | FileRole::TsConfig) => {
                    snapshot
                        .configs
                        .push((sf.path(db).clone(), role, sf.text(db).clone()))
                }
                _ => {}
            }
        }
        snapshot.files.sort();
        snapshot.configs.sort_by(|a, b| a.0.cmp(&b.0));
        snapshot
    }

    fn resolver(&self) -> Resolver {
        Resolver(Arc::new(WorkspaceResolver::new(
            self.files.iter().cloned(),
            self.configs
                .iter()
                .map(|(path, role, text)| (path.as_str(), *role, text.as_str())),
        )))
    }
}

impl TsMirror {
    /// Builds the mirror for a workspace's files. Creation needs only `&db`:
    /// initial values ride on the inputs, no setters.
    pub fn new(db: &dyn salsa::Database, source_files: &[SourceFile]) -> TsMirror {
        let snapshot = Snapshot::of(db, source_files);
        let toolchain =
            Toolchain::builder(snapshot.resolver(), Loader(Arc::new(NoDependencies)), 0)
                .durability(salsa::Durability::HIGH)
                .new(db);
        let mut files = BTreeMap::new();
        let mirrored = collect(db, source_files, &mut files);
        TsMirror {
            ws: TsWorkspace::builder(toolchain, mirrored, Vec::new())
                .durability(salsa::Durability::MEDIUM)
                .new(db),
            files,
            snapshot,
        }
    }

    /// Reconciles the mirror with the workspace's current file set and config
    /// files: new TypeScript files gain inputs, removed ones drop out, and the
    /// resolver is rebuilt when what it was built from changed.
    pub fn sync(&mut self, db: &mut dyn salsa::Database, source_files: &[SourceFile]) {
        let mirrored = collect(db, source_files, &mut self.files);
        let live: std::collections::BTreeSet<u32> =
            mirrored.iter().map(|f| f.file_id(db)).collect();
        self.files.retain(|_, sf| live.contains(&sf.file_id(db)));
        if self.ws.files(db) != &mirrored {
            self.ws.set_files(db).to(mirrored);
        }

        let snapshot = Snapshot::of(db, source_files);
        if snapshot != self.snapshot {
            let toolchain = self.ws.toolchain(db);
            toolchain
                .set_resolver(db)
                .with_durability(salsa::Durability::HIGH)
                .to(snapshot.resolver());
            self.snapshot = snapshot;
        }
    }

    /// Updates one mirrored file's text, if it is a TypeScript file the mirror
    /// holds. Only on real change, so salsa can backdate no-op saves.
    pub fn set_text(&mut self, db: &mut dyn salsa::Database, path: &str, text: &str) {
        if let Some(&sf) = self.files.get(path)
            && &**sf.text(db) != text
        {
            sf.set_text(db).to(Arc::from(text));
        }
    }
}

/// The mirrored file list for the workspace's current TypeScript files,
/// creating inputs for files not yet mirrored.
fn collect(
    db: &dyn salsa::Database,
    source_files: &[SourceFile],
    mirrored: &mut BTreeMap<String, encore_tstypes::SourceFile>,
) -> Vec<encore_tstypes::SourceFile> {
    let mut files: Vec<encore_tstypes::SourceFile> = source_files
        .iter()
        .filter(|sf| sf.role(db) == FileRole::TypeScript)
        .map(|&sf| {
            let path = sf.path(db).clone();
            *mirrored.entry(path.clone()).or_insert_with(|| {
                encore_tstypes::SourceFile::builder(
                    Arc::from(ts_path(&path)),
                    Arc::from(sf.text(db).as_str()),
                    sf.file_id(db),
                )
                .durability(salsa::Durability::MEDIUM)
                .new(db)
            })
        })
        .collect();
    files.sort_by(|a, b| a.path(db).cmp(b.path(db)));
    files
}

/// The loader for dependency source. Nothing resolves outside the workspace
/// (see the module docs), so nothing is ever read through it.
struct NoDependencies;

impl FileLoader for NoDependencies {
    fn read(&self, _path: &str) -> Option<Arc<str>> {
        None
    }
}

/// Resolves import specifiers against the workspace: relative paths (with
/// TypeScript's extension rules), `tsconfig.json` `paths` and `baseUrl`, and
/// the packages the workspace's `package.json`s declare.
pub struct WorkspaceResolver {
    /// The TypeScript files, by their [`ts_path`]s, which a resolution
    /// answers with.
    files: HashSet<String>,
    tsconfigs: HashMap<PathBuf, TsConfig>,
    packages: BTreeMap<String, Package>,
}

/// The resolution-relevant part of one `tsconfig.json`, with `extends`
/// followed.
struct TsConfig {
    base_url: Option<PathBuf>,
    /// `paths` patterns, longest prefix first, with their substitutions
    /// resolved to absolute paths (a `*` left in place).
    paths: Vec<(String, Vec<String>)>,
}

/// A package a `package.json` in the workspace declares.
pub struct Package {
    pub name: String,
    pub dir: PathBuf,
    exports: Option<serde_json::Value>,
    /// `types`, `typings`, `module` and `main`, in that order of preference.
    entries: Vec<String>,
}

/// Try the full name first, then successively shorter names ending at a
/// slash. Resolution and fallback dependencies must pick the same package.
pub(crate) fn workspace_package<'a, T>(
    packages: &'a BTreeMap<String, T>,
    mut specifier: &str,
) -> Option<&'a T> {
    // A single package is common. Check it once even for long subpaths.
    if packages.len() <= 1 {
        let (name, pkg) = packages.first_key_value()?;
        let rest = specifier.strip_prefix(name)?;
        return (rest.is_empty() || rest.starts_with('/')).then_some(pkg);
    }
    loop {
        if let Some(pkg) = packages.get(specifier) {
            return Some(pkg);
        }
        specifier = specifier.rsplit_once('/')?.0;
    }
}

impl WorkspaceResolver {
    pub fn new<'a>(
        files: impl IntoIterator<Item = String>,
        configs: impl IntoIterator<Item = (&'a str, FileRole, &'a str)>,
    ) -> WorkspaceResolver {
        let mut tsconfig_texts: HashMap<PathBuf, &str> = HashMap::new();
        let mut packages = BTreeMap::new();
        for (path, role, text) in configs {
            match role {
                FileRole::TsConfig => {
                    tsconfig_texts.insert(PathBuf::from(path), text);
                }
                FileRole::PackageJson => {
                    if let Some(pkg) = parse_package(Path::new(path), text) {
                        // The last declaration wins for duplicate names.
                        packages.insert(pkg.name.clone(), pkg);
                    }
                }
                _ => {}
            }
        }
        // Only a directory's own `tsconfig.json` applies to it; the others
        // (`tsconfig.base.json`, …) matter only through `extends`.
        let tsconfigs = tsconfig_texts
            .keys()
            .filter(|p| p.file_name().is_some_and(|n| n == "tsconfig.json"))
            .filter_map(|p| {
                let config = parse_tsconfig(p, &tsconfig_texts, 0)?;
                Some((p.parent()?.to_path_buf(), config))
            })
            .collect();
        WorkspaceResolver {
            files: files.into_iter().collect(),
            tsconfigs,
            packages,
        }
    }

    /// The first of `base`'s file candidates the workspace has: the path
    /// itself, TypeScript's source for a `.js` specifier, the path with a
    /// TypeScript extension, then a JavaScript one, and its directory index.
    fn probe(&self, base: &Path) -> Option<Arc<str>> {
        let base = ts_path(&normalize(base).to_string_lossy());
        if self.files.contains(&base) {
            return Some(Arc::from(base));
        }

        // Try candidates in order in one buffer. Most imports resolve on
        // the first extension, without ever probing directory indexes.
        let mut candidate = String::with_capacity(base.len() + "/index.d.ts".len());
        let mut probe = |stem: &str, ext: &str| {
            candidate.clear();
            candidate.push_str(stem);
            candidate.push_str(ext);
            self.files
                .get(&candidate)
                .map(|file| Arc::from(file.as_str()))
        };
        // TypeScript ESM: `./x.js` names the module compiled from `./x.ts`.
        for (js, ts) in [
            (".js", ".ts"),
            (".js", ".tsx"),
            (".jsx", ".tsx"),
            (".mjs", ".mts"),
            (".cjs", ".cts"),
        ] {
            if let Some(stem) = base.strip_suffix(js)
                && let Some(file) = probe(stem, ts)
            {
                return Some(file);
            }
        }
        // TypeScript before JavaScript, as `tsc` and the runtimes that run
        // TypeScript resolve.
        const EXTENSIONS: [&str; 9] = [
            ".ts", ".tsx", ".mts", ".cts", ".d.ts", ".js", ".jsx", ".mjs", ".cjs",
        ];
        let mut stem = base;
        if let Some(file) = EXTENSIONS.iter().find_map(|ext| probe(&stem, ext)) {
            return Some(file);
        }
        stem.push_str("/index");
        EXTENSIONS.iter().find_map(|ext| probe(&stem, ext))
    }

    /// The `tsconfig.json` governing a directory, a [`ts_path`]: the nearest
    /// one at or above it.
    fn tsconfig_for(&self, dir: &str) -> Option<&TsConfig> {
        if self.tsconfigs.is_empty() {
            return None;
        }
        let dir = native_path(dir);
        // A single root config needn't be probed at every ancestor.
        if self.tsconfigs.len() == 1 {
            let (root, config) = self.tsconfigs.iter().next()?;
            return dir.starts_with(root).then_some(config);
        }
        dir.ancestors()
            .find_map(|dir| self.tsconfigs.get(dir))
            // A bare tsconfig.json has the empty directory as its parent.
            // It was a prefix even of absolute paths in mixed workspaces.
            .or_else(|| self.tsconfigs.get(Path::new("")))
    }

    /// The workspace package `specifier` names (`pkg` or `pkg/sub`), and the
    /// subpath within it (`.` or `./sub`).
    pub(crate) fn package_of(&self, specifier: &str) -> Option<(&Package, String)> {
        let pkg = workspace_package(&self.packages, specifier)?;
        let sub = &specifier[pkg.name.len()..];
        Some((
            pkg,
            if sub.is_empty() {
                ".".to_string()
            } else {
                format!(".{sub}")
            },
        ))
    }

    fn resolve_package(&self, specifier: &str) -> Option<Arc<str>> {
        let (pkg, subpath) = self.package_of(specifier)?;
        let mut targets: Vec<String> = Vec::new();
        // A package with `exports` exposes what they list, and nothing else.
        if let Some(exports) = &pkg.exports {
            let exported = export_targets(exports, &subpath);
            if exported.is_empty() {
                return None;
            }
            targets.extend(exported);
        }
        if subpath == "." {
            targets.extend(pkg.entries.iter().cloned());
            targets.push("./index".to_string());
            targets.push("./src/index".to_string());
        } else {
            targets.push(subpath.clone());
            targets.push(format!("./src/{}", &subpath[2..]));
        }
        for target in &targets {
            if let Some(found) = self.probe(&pkg.dir.join(native_path(target))) {
                return Some(found);
            }
            // A target naming build output (`./dist/index.js`) stands for the
            // source it is compiled from, by the common `src` → `dist` layout.
            if let Some(source) = target.replacen("/dist/", "/src/", 1).strip_suffix(".d.ts")
                && let Some(found) = self.probe(&pkg.dir.join(native_path(source)))
            {
                return Some(found);
            }
            let source = target.replacen("/dist/", "/src/", 1);
            if source != *target
                && let Some(found) = self.probe(&pkg.dir.join(native_path(&source)))
            {
                return Some(found);
            }
        }
        None
    }
}

impl ModuleResolver for WorkspaceResolver {
    fn resolve(&self, importer_dir: &str, specifier: &str) -> Option<Arc<str>> {
        let relative = specifier.starts_with("./")
            || specifier.starts_with("../")
            || specifier == "."
            || specifier == "..";
        if relative {
            return self.probe(&native_path(importer_dir).join(native_path(specifier)));
        }
        if specifier.starts_with('/') {
            return self.probe(&native_path(specifier));
        }
        if let Some(config) = self.tsconfig_for(importer_dir) {
            for (pattern, substitutions) in &config.paths {
                let Some(matched) = match_pattern(pattern, specifier) else {
                    continue;
                };
                for substitution in substitutions {
                    if let Some(found) =
                        self.probe(&native_path(&substitution.replace('*', matched)))
                    {
                        return Some(found);
                    }
                }
            }
            if let Some(base) = &config.base_url
                && let Some(found) = self.probe(&base.join(native_path(specifier)))
            {
                return Some(found);
            }
        }
        self.resolve_package(specifier)
    }
}

/// Matches a `paths`/`exports` pattern (with at most one `*`) against a
/// specifier, returning what the `*` matched (empty for an exact pattern).
fn match_pattern<'s>(pattern: &str, specifier: &'s str) -> Option<&'s str> {
    match pattern.split_once('*') {
        None => (pattern == specifier).then_some(""),
        Some((prefix, suffix)) => {
            let rest = specifier.strip_prefix(prefix)?;
            let matched = rest.strip_suffix(suffix)?;
            Some(matched)
        }
    }
}

/// The targets a package's `exports` gives a subpath (`.` or `./sub`), in
/// preference order: the `types`, `import`, `default`, `require` and `node`
/// conditions, and every entry of a fallback array.
fn export_targets(exports: &serde_json::Value, subpath: &str) -> Vec<String> {
    use serde_json::Value;
    fn conditions(value: &Value, star: &str, out: &mut Vec<String>) {
        match value {
            Value::String(s) => out.push(s.replace('*', star)),
            Value::Array(items) => items.iter().for_each(|v| conditions(v, star, out)),
            Value::Object(map) => {
                for key in ["types", "import", "default", "require", "node"] {
                    if let Some(v) = map.get(key) {
                        conditions(v, star, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    match exports {
        Value::Object(map) if map.keys().any(|k| k.starts_with('.')) => {
            // Subpath exports: an exact key, else the longest matching pattern.
            if let Some(value) = map.get(subpath) {
                conditions(value, "", &mut out);
            } else if let Some((matched, value)) = map
                .iter()
                .filter_map(|(key, value)| match_pattern(key, subpath).map(|m| (key, m, value)))
                .max_by_key(|(key, _, _)| key.len())
                .map(|(_, m, value)| (m, value))
            {
                conditions(value, matched, &mut out);
            }
        }
        // Conditions (or a string) for the package root alone.
        other if subpath == "." => conditions(other, "", &mut out),
        _ => {}
    }
    out
}

/// The package a `package.json` declares, if it names one.
pub fn parse_package(path: &Path, text: &str) -> Option<Package> {
    let json: serde_json::Value =
        serde_json::from_str(&encore_lib::manifest::hujson::standardize(text)).ok()?;
    let name = json.get("name")?.as_str()?.to_string();
    let entries = ["types", "typings", "module", "main"]
        .iter()
        .filter_map(|field| json.get(field).and_then(|v| v.as_str()))
        .map(str::to_string)
        .collect();
    Some(Package {
        name,
        dir: path.parent().unwrap_or(Path::new("")).to_path_buf(),
        exports: json.get("exports").cloned(),
        entries,
    })
}

/// Reads a `tsconfig`, following a relative `extends` to another workspace
/// config for the settings this one leaves unset.
fn parse_tsconfig(path: &Path, texts: &HashMap<PathBuf, &str>, depth: u32) -> Option<TsConfig> {
    let text = texts.get(path)?;
    let json: serde_json::Value =
        serde_json::from_str(&encore_lib::manifest::hujson::standardize(text)).ok()?;
    let dir = path.parent().unwrap_or(Path::new("")).to_path_buf();
    let options = json.get("compilerOptions");

    let parent = json
        .get("extends")
        .and_then(|e| e.as_str())
        .filter(|e| e.starts_with('.') && depth < 8)
        .and_then(|e| {
            // `./tsconfig.base` names `./tsconfig.base.json`.
            let target = normalize(&dir.join(native_path(e)));
            let target = if target.extension().is_some_and(|x| x == "json") {
                target
            } else {
                PathBuf::from(format!("{}.json", target.to_string_lossy()))
            };
            parse_tsconfig(&target, texts, depth + 1)
        });

    let base_url = options
        .and_then(|o| o.get("baseUrl"))
        .and_then(|b| b.as_str())
        .map(|b| normalize(&dir.join(native_path(b))))
        .or_else(|| parent.as_ref().and_then(|p| p.base_url.clone()));
    let paths = match options
        .and_then(|o| o.get("paths"))
        .and_then(|p| p.as_object())
    {
        Some(map) => {
            // Relative to `baseUrl` when set, else to the config's directory.
            let base = base_url.clone().unwrap_or_else(|| dir.clone());
            let mut paths: Vec<(String, Vec<String>)> = map
                .iter()
                .map(|(pattern, subs)| {
                    let subs = subs
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|s| s.as_str())
                        .map(|s| {
                            normalize(&base.join(native_path(s)))
                                .to_string_lossy()
                                .into_owned()
                        })
                        .collect();
                    (pattern.clone(), subs)
                })
                .collect();
            paths.sort_by_key(|(pattern, _)| {
                std::cmp::Reverse(pattern.split('*').next().unwrap_or("").len())
            });
            paths
        }
        None => parent.map(|p| p.paths).unwrap_or_default(),
    };
    Some(TsConfig { base_url, paths })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolver(files: &[&str], configs: &[(&str, FileRole, &str)]) -> WorkspaceResolver {
        WorkspaceResolver::new(files.iter().map(|f| f.to_string()), configs.iter().copied())
    }

    fn resolve(r: &WorkspaceResolver, dir: &str, spec: &str) -> Option<String> {
        r.resolve(dir, spec).map(|p| p.to_string())
    }

    #[test]
    fn relative_specifiers_follow_typescripts_extension_rules() {
        let r = resolver(
            &[
                "/app/a.ts",
                "/app/b.tsx",
                "/app/lib/index.ts",
                "/app/esm.ts",
            ],
            &[],
        );
        assert_eq!(resolve(&r, "/app", "./a").as_deref(), Some("/app/a.ts"));
        assert_eq!(resolve(&r, "/app", "./b").as_deref(), Some("/app/b.tsx"));
        assert_eq!(
            resolve(&r, "/app/x", "../lib").as_deref(),
            Some("/app/lib/index.ts")
        );
        assert_eq!(
            resolve(&r, "/app", "./esm.js").as_deref(),
            Some("/app/esm.ts")
        );
        assert_eq!(resolve(&r, "/app", "./missing"), None);
        assert_eq!(
            resolve(&r, "/app", "react"),
            None,
            "installed packages are not app source"
        );
    }

    #[test]
    fn exact_files_precede_esm_rewrites_then_extensions_then_indexes() {
        let r = resolver(
            &[
                "/app/a.js",
                "/app/a.ts",
                "/app/b.ts",
                "/app/b.tsx",
                "/app/b.js.ts",
                "/app/c.tsx",
                "/app/c.js.ts",
                "/app/d.js",
                "/app/d/index.ts",
                "/app/e.js/index.d.ts",
            ],
            &[],
        );
        for (spec, file) in [
            ("./a.js", "/app/a.js"),
            ("./a", "/app/a.ts"),
            ("./b.js", "/app/b.ts"),
            ("./c.js", "/app/c.tsx"),
            ("./d", "/app/d.js"),
            ("./e.js", "/app/e.js/index.d.ts"),
        ] {
            assert_eq!(resolve(&r, "/app", spec).as_deref(), Some(file), "{spec}");
        }
    }

    #[test]
    fn the_nearest_config_governs_only_its_subtree() {
        let r = resolver(
            &["/app/util.ts", "/app/api/util.ts"],
            &[
                (
                    "/app/tsconfig.json",
                    FileRole::TsConfig,
                    r#"{"compilerOptions":{"baseUrl":"."}}"#,
                ),
                (
                    "/app/api/tsconfig.json",
                    FileRole::TsConfig,
                    r#"{"compilerOptions":{"baseUrl":"."}}"#,
                ),
            ],
        );
        assert_eq!(
            resolve(&r, "/app/api/src", "util").as_deref(),
            Some("/app/api/util.ts")
        );
        assert_eq!(
            resolve(&r, "/app/apis", "util").as_deref(),
            Some("/app/util.ts")
        );
        assert_eq!(resolve(&r, "/other", "util"), None);
    }

    #[test]
    fn a_bare_root_config_also_applies_to_absolute_importers() {
        let r = resolver(
            &["src/store.ts"],
            &[
                (
                    "tsconfig.json",
                    FileRole::TsConfig,
                    r#"{"compilerOptions":{"baseUrl":"."}}"#,
                ),
                ("/app/api/tsconfig.json", FileRole::TsConfig, "{}"),
            ],
        );
        assert_eq!(
            resolve(&r, "/app", "src/store").as_deref(),
            Some("src/store.ts")
        );
        assert_eq!(resolve(&r, "/app/api", "src/store"), None);
    }

    #[test]
    fn package_names_match_whole_segments_and_prefer_the_last_duplicate() {
        let r = resolver(
            &[
                "/app/first/src/db.ts",
                "/app/last/src/db.ts",
                "/app/parent/lib/db.ts",
            ],
            &[
                (
                    "/app/parent/package.json",
                    FileRole::PackageJson,
                    r#"{"name":"@app"}"#,
                ),
                (
                    "/app/first/package.json",
                    FileRole::PackageJson,
                    r#"{"name":"@app/lib"}"#,
                ),
                (
                    "/app/last/package.json",
                    FileRole::PackageJson,
                    r#"{"name":"@app/lib"}"#,
                ),
            ],
        );
        assert_eq!(
            resolve(&r, "/app", "@app/lib/db").as_deref(),
            Some("/app/last/src/db.ts")
        );
        assert_eq!(r.package_of("@app/library").unwrap().0.name, "@app");
        assert!(r.package_of("@apps/lib").is_none());
    }

    #[test]
    fn extensionless_specifiers_reach_every_module_extension() {
        let r = resolver(
            &[
                "/app/db.mts",
                "/app/legacy.cts",
                "/app/plain.js",
                "/app/storage/index.mts",
                "/app/queue/index.cjs",
            ],
            &[],
        );
        for (spec, file) in [
            ("./db", "/app/db.mts"),
            ("./legacy", "/app/legacy.cts"),
            ("./plain", "/app/plain.js"),
            ("./storage", "/app/storage/index.mts"),
            ("./queue", "/app/queue/index.cjs"),
        ] {
            assert_eq!(resolve(&r, "/app", spec).as_deref(), Some(file), "{spec}");
        }
    }

    #[test]
    fn tsconfig_paths_and_base_url_resolve_through_extends() {
        let r = resolver(
            &["/app/src/lib/db.ts", "/app/src/util.ts"],
            &[
                (
                    "/app/tsconfig.base.json",
                    FileRole::TsConfig,
                    r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@lib/*": ["src/lib/*"] } } }"#,
                ),
                (
                    "/app/tsconfig.json",
                    FileRole::TsConfig,
                    "{\n  // Comments and trailing commas are fine.\n  \"extends\": \"./tsconfig.base\",\n}",
                ),
            ],
        );
        assert_eq!(
            resolve(&r, "/app/src", "@lib/db").as_deref(),
            Some("/app/src/lib/db.ts")
        );
        assert_eq!(
            resolve(&r, "/app/src", "src/util").as_deref(),
            Some("/app/src/util.ts")
        );
    }

    #[test]
    fn workspace_packages_resolve_by_name_through_exports_or_source_layout() {
        let r = resolver(
            &[
                "/app/packages/shared/src/index.ts",
                "/app/packages/shared/src/db.ts",
                "/app/packages/plain/index.ts",
            ],
            &[
                (
                    "/app/packages/shared/package.json",
                    FileRole::PackageJson,
                    r#"{ "name": "@acme/shared", "exports": { ".": { "types": "./dist/index.d.ts", "default": "./dist/index.js" }, "./*": "./dist/*.js" } }"#,
                ),
                (
                    "/app/packages/plain/package.json",
                    FileRole::PackageJson,
                    r#"{ "name": "plain" }"#,
                ),
            ],
        );
        assert_eq!(
            resolve(&r, "/app/svc", "@acme/shared").as_deref(),
            Some("/app/packages/shared/src/index.ts")
        );
        assert_eq!(
            resolve(&r, "/app/svc", "@acme/shared/db").as_deref(),
            Some("/app/packages/shared/src/db.ts")
        );
        assert_eq!(
            resolve(&r, "/app/svc", "plain").as_deref(),
            Some("/app/packages/plain/index.ts")
        );
        assert_eq!(resolve(&r, "/app/svc", "@acme/other"), None);
    }

    #[test]
    fn a_package_with_exports_exposes_nothing_else() {
        let r = resolver(
            &[
                "/app/packages/lib/src/index.mts",
                "/app/packages/lib/src/public.mts",
                "/app/packages/lib/src/private.mts",
            ],
            &[(
                "/app/packages/lib/package.json",
                FileRole::PackageJson,
                r#"{ "name": "@acme/lib", "exports": { ".": "./dist/index.mjs", "./public": "./dist/public.mjs" } }"#,
            )],
        );
        assert_eq!(
            resolve(&r, "/app/svc", "@acme/lib").as_deref(),
            Some("/app/packages/lib/src/index.mts")
        );
        assert_eq!(
            resolve(&r, "/app/svc", "@acme/lib/public").as_deref(),
            Some("/app/packages/lib/src/public.mts")
        );
        assert_eq!(resolve(&r, "/app/svc", "@acme/lib/private"), None);
        assert!(r.package_of("@acme/library").is_none());
    }
}
