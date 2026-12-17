//! Where config values are written, and how they are layered into one value
//! per config for an environment.
//!
//! Each config has a file of its own, named after it, holding its value:
//!
//! ```text
//! orders/checkout.config.toml               the value, in every environment
//! orders/checkout.production.config.toml    over it, in production-type environments
//! orders/checkout.@prod-eu.config.toml      over that, in the environment named prod-eu
//! orders/checkout.user.config.toml          over everything, for this developer (gitignored)
//! flags.config.json                         a shared or global config, at the app root
//! ```
//!
//! A service's own config lives beside its `encore.service.json`; a shared or
//! global one beside `encore.app.json`. Either `.toml` or `.json` may be used, one
//! per file name. YAML is not supported: no editor of it keeps a file's
//! comments and layout as `toml_edit` does for TOML, and values are set in
//! files by tools as well as by hand (see [`edit`]). A `.yaml` or `.yml`
//! config file is reported, rather than ignored. The layers, lowest first:
//!
//! 1. the defaults in code (nothing is written for them),
//! 2. `<name>.config.<ext>`,
//! 3. `<name>.<env type>.config.<ext>`, the type being one of [`EnvType`],
//! 4. `<name>.@<env name>.config.<ext>`,
//! 5. Encore Cloud's value for the environment (not read here),
//! 6. `<name>.user.config.<ext>`, the user override: a developer's own values
//!    on their own machine, applied when the [`Target`] asks for it — on
//!    `encore run`, never in tests. It is gitignored (`*.user.config.*`).
//!
//! They are merged with JSON Merge Patch ([`crate::merge`]). Each layer is
//! checked against the schema as a partial value, so a mistake is reported in
//! the file that makes it; the merged value is then checked in full.
//!
//! A file named like a config but for none the directory declares is ignored,
//! since other tools use the same pattern (`jest.config.json`) — unless its
//! name is close to a declared config's, which is reported as a likely typo.
//!
//! The files are read once ([`list_dir`], [`Listing`]), leaving out what the
//! caller's ignore rules do, but never a user override; everything else here
//! works on what was read, so a parse session that holds the files as inputs
//! resolves them with the same functions ([`resolve_config`]).

pub mod edit;
mod json;
pub mod link;
mod toml;

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::merge::merge_patch;
use crate::pointer;
use crate::validate::{Mode, validate};

/// What names the user override in a config file's name:
/// `<name>.user.config.<ext>`. Reserved: no environment type is called this.
pub const USER: &str = "user";

/// The gitignore pattern that keeps every user override out of the repo.
pub const USER_GITIGNORE: &str = "*.user.config.*";

/// The suffix every config file name ends with, before its extension.
pub const SUFFIX: &str = ".config";

/// A 1-based line and column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Position {
    pub line: u32,
    pub column: u32,
}

/// Where each node of a parsed file was written, by JSON pointer: an object
/// member at its key, anything else where it starts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Positions(BTreeMap<String, Position>);

impl Positions {
    pub fn get(&self, pointer: &str) -> Option<Position> {
        self.0.get(pointer).copied()
    }

    /// The position of `pointer`, or of its nearest ancestor that has one.
    pub fn nearest(&self, pointer: &str) -> Option<Position> {
        let mut at = pointer;
        loop {
            if let Some(p) = self.0.get(at) {
                return Some(*p);
            }
            at = pointer::parent(at)?;
        }
    }
}

/// A parsed config file.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub value: Value,
    pub positions: Positions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub position: Option<Position>,
}

/// A config file's format, by its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Format {
    Toml,
    Json,
}

impl Format {
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext {
            "toml" => Some(Format::Toml),
            "json" => Some(Format::Json),
            _ => None,
        }
    }
}

/// Parses a config file's text. An empty file sets nothing: it is `{}`. A
/// top-level `$schema` key names the schema an editor checks the file
/// against (see [`link`]), and is left out of the value.
pub fn parse(format: Format, text: &str) -> Result<Parsed, ParseError> {
    let mut parsed = match format {
        Format::Toml => toml::parse(text),
        Format::Json => json::parse(text),
    }?;
    if let Value::Object(map) = &mut parsed.value {
        map.remove(crate::ide::SCHEMA_KEY);
    }
    Ok(parsed)
}

/// The type of environment an overlay applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnvType {
    /// `encore run`.
    Local,
    /// `encore test`.
    Test,
    Development,
    Preview,
    Production,
}

impl EnvType {
    pub const ALL: [EnvType; 5] = [
        EnvType::Local,
        EnvType::Test,
        EnvType::Development,
        EnvType::Preview,
        EnvType::Production,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            EnvType::Local => "local",
            EnvType::Test => "test",
            EnvType::Development => "development",
            EnvType::Preview => "preview",
            EnvType::Production => "production",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == s)
    }
}

/// What an overlay file applies to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Overlay {
    /// Every environment: `<name>.config.<ext>`.
    Base,
    /// Environments of a type: `<name>.<type>.config.<ext>`. Held as written,
    /// so a misspelled type can be reported.
    EnvType(String),
    /// The environment of this name: `<name>.@<env>.config.<ext>`.
    EnvName(String),
    /// The user override: `<name>.user.config.<ext>`.
    User,
}

/// What a file name says, if it names a config file: the config, the overlay
/// and the format.
pub fn classify(file_name: &str) -> Option<(String, Overlay, Format)> {
    let (rest, ext) = file_name.rsplit_once('.')?;
    let format = Format::from_extension(ext)?;
    let rest = rest.strip_suffix(SUFFIX)?;
    let (name, overlay) = match rest.split_once('.') {
        None => (rest, Overlay::Base),
        Some((name, USER)) => (name, Overlay::User),
        Some((name, q)) => match q.strip_prefix('@') {
            Some(env) => (name, Overlay::EnvName(env.to_string())),
            None => (name, Overlay::EnvType(q.to_string())),
        },
    };
    crate::is_config_name(name).then(|| (name.to_string(), overlay, format))
}

/// Whether a change to `path` may change a config's value, or what is said
/// about one: whether it is named like a config file, of any layer, or like a
/// YAML one, which is reported.
pub fn is_config_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| classify(n).is_some() || yaml_config(n).is_some())
}

/// The config a file name names, if it is a YAML config file:
/// `<name>[.<overlay>].config.yaml` (or `.yml`), which is not supported.
fn yaml_config(file_name: &str) -> Option<String> {
    let rest = file_name
        .strip_suffix(".yaml")
        .or_else(|| file_name.strip_suffix(".yml"))?
        .strip_suffix(SUFFIX)?;
    let name = rest.split('.').next()?;
    crate::is_config_name(name).then(|| name.to_string())
}

/// The environment values are layered for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Target {
    pub env_type: EnvType,
    /// Empty when no `@<name>` overlay applies.
    pub env_name: String,
    /// Whether the user overrides (`<name>.user.config.<ext>`) apply: on a
    /// developer's own `encore run`.
    pub user_override: bool,
}

/// Which config: its service for a service's own, `None` for a shared or
/// global one. A config name has one scope across the app, so the service only
/// tells apart services' own configs of one name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConfigKey {
    pub service: Option<String>,
    pub name: String,
}

impl fmt::Display for ConfigKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.service {
            Some(svc) => write!(f, "{svc}.{}", self.name),
            None => f.write_str(&self.name),
        }
    }
}

/// A config the app declares: what values are resolved for.
#[derive(Debug, Clone, PartialEq)]
pub struct Decl {
    pub key: ConfigKey,
    /// Its JSON Schema, as the metadata carries it.
    pub schema: Value,
}

/// Where a service's files are: its root directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceDir {
    pub name: String,
    /// Absolute, or relative to the app root.
    pub dir: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
}

/// Something wrong with the app's config values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    /// The file it is in, when it is in one.
    pub file: Option<PathBuf>,
    pub position: Option<Position>,
    /// The config it is about, when it is about one.
    pub config: Option<ConfigKey>,
    pub message: String,
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(file) = &self.file {
            write!(f, "{}", file.display())?;
            if let Some(p) = self.position {
                write!(f, ":{}:{}", p.line, p.column)?;
            }
            f.write_str(": ")?;
        }
        f.write_str(&self.message)
    }
}

/// A config's value for the target.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedConfig {
    pub key: ConfigKey,
    /// The merged value. Only to be used when `valid`.
    pub value: Value,
    /// Whether every layer and the merged value satisfy the schema.
    pub valid: bool,
    /// The files that contributed, lowest layer first.
    pub layers: Vec<LayerSource>,
    /// Where each value in `value` was set: by JSON pointer, each leaf (a
    /// scalar, an array, an empty object) with the layer that set it last.
    pub origins: BTreeMap<String, Origin>,
}

impl ResolvedConfig {
    /// The files that contributed, lowest layer first.
    pub fn sources(&self) -> impl Iterator<Item = &Path> {
        self.layers.iter().map(|l| l.file.as_path())
    }
}

/// One file a config's value came from.
#[derive(Debug, Clone, PartialEq)]
pub struct LayerSource {
    pub file: PathBuf,
    pub overlay: Overlay,
    /// What the file itself sets: the patch merged onto the layers below.
    pub value: Value,
    /// Where the file's nodes were written.
    pub positions: Positions,
}

impl LayerSource {
    /// Each value the file sets, by JSON pointer, with where it is written:
    /// its scalars, arrays and empty objects, and its nulls, which delete.
    pub fn leaves(&self) -> Vec<(String, Option<Position>)> {
        fn walk(
            value: &Value,
            at: &str,
            positions: &Positions,
            out: &mut Vec<(String, Option<Position>)>,
        ) {
            match value {
                Value::Object(members) if !members.is_empty() || at.is_empty() => {
                    for (key, value) in members {
                        walk(value, &pointer::push(at, key), positions, out);
                    }
                }
                _ => out.push((at.to_string(), positions.get(at))),
            }
        }
        let mut out = Vec::new();
        walk(&self.value, "", &self.positions, &mut out);
        out.sort();
        out
    }
}

/// Where one value in a resolved config was set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Origin {
    /// Which of [`ResolvedConfig::layers`].
    pub layer: usize,
    /// Where in that file.
    pub position: Option<Position>,
}

/// Every declared config's value for a target, and what is wrong with them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Resolution {
    pub configs: Vec<ResolvedConfig>,
    pub diagnostics: Vec<Diagnostic>,
}

impl Resolution {
    /// Whether nothing is wrong enough to stop a value being used.
    pub fn is_valid(&self) -> bool {
        self.configs.iter().all(|c| c.valid)
            && !self
                .diagnostics
                .iter()
                .any(|d| d.severity == Severity::Error)
    }

    pub fn get(&self, key: &ConfigKey) -> Option<&ResolvedConfig> {
        self.configs.iter().find(|c| &c.key == key)
    }

    /// The resolution of `configs`, with `diagnostics` in the order they are
    /// shown: by file, then where in it.
    pub fn new(configs: Vec<ResolvedConfig>, mut diagnostics: Vec<Diagnostic>) -> Self {
        sort(&mut diagnostics);
        Resolution {
            configs,
            diagnostics,
        }
    }
}

/// Sorts diagnostics as they are shown: by file, then where in it.
fn sort(diagnostics: &mut [Diagnostic]) {
    diagnostics
        .sort_by(|a, b| (&a.file, a.position, &a.message).cmp(&(&b.file, b.position, &b.message)));
}

/// A file named like a config file, as it was read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FoundFile {
    pub path: PathBuf,
    /// What it holds, or why it could not be read.
    pub text: Result<String, String>,
}

impl FoundFile {
    /// Reads the file at `path`.
    pub fn read(path: PathBuf) -> Self {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("failed to read file: {e}"));
        FoundFile { path, text }
    }
}

/// Whether `path` is a user override: a file the gitignore pattern
/// [`USER_GITIGNORE`] matches.
pub fn is_user_override(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.find(".user.config."))
        .is_some_and(|at| at > 0)
}

/// The config files in `dir`, by path: each regular file named like a config
/// file, of any layer, or like a YAML one, read. One `ignored` says is
/// ignored is left out — a file the app's `.gitignore` or `.encoreignore`
/// leaves out of the repository is not one of its values — unless it is a
/// user override, which is gitignored by design and read all the same.
pub fn list_dir(dir: &Path, ignored: &dyn Fn(&Path) -> bool) -> Vec<FoundFile> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<FoundFile> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .filter(|path| is_config_file(path))
        .filter(|path| is_user_override(path) || !ignored(path))
        .map(FoundFile::read)
        .collect();
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// The directory the files of the config `key` are in: a service's own
/// config's beside its `encore.service.json`, a shared or global one's
/// beside `encore.app.json`. `None` for a service's config whose service has no
/// directory.
pub fn config_dir(app_root: &Path, services: &[ServiceDir], key: &ConfigKey) -> Option<PathBuf> {
    match &key.service {
        None => Some(app_root.to_path_buf()),
        Some(svc) => services.iter().find(|s| &s.name == svc).map(|s| {
            // `join("")` would add a separator, and the app root would be
            // two directories.
            if s.dir.as_os_str().is_empty() {
                app_root.to_path_buf()
            } else {
                app_root.join(&s.dir)
            }
        }),
    }
}

/// The directories config files are read from — the app root, and each
/// declared config's — with the configs declared in each.
fn dirs_of<'a>(
    app_root: &Path,
    services: &[ServiceDir],
    decls: &'a [Decl],
) -> BTreeMap<PathBuf, Vec<&'a Decl>> {
    let mut dirs: BTreeMap<PathBuf, Vec<&Decl>> = BTreeMap::new();
    dirs.entry(app_root.to_path_buf()).or_default();
    for decl in decls {
        if let Some(dir) = config_dir(app_root, services, &decl.key) {
            dirs.entry(dir).or_default().push(decl);
        }
    }
    dirs
}

/// The config files of the directories configs are declared in, as they
/// were read: what values are resolved from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Listing {
    dirs: BTreeMap<PathBuf, Vec<FoundFile>>,
}

impl Listing {
    /// Lists the directories the configs `decls` declare are in (see
    /// [`list_dir`]).
    pub fn read(
        app_root: &Path,
        services: &[ServiceDir],
        decls: &[Decl],
        ignored: &dyn Fn(&Path) -> bool,
    ) -> Self {
        Listing {
            dirs: dirs_of(app_root, services, decls)
                .into_keys()
                .map(|dir| {
                    let files = list_dir(&dir, ignored);
                    (dir, files)
                })
                .collect(),
        }
    }

    /// The files listed in `dir`, by path.
    pub fn files(&self, dir: &Path) -> &[FoundFile] {
        self.dirs.get(dir).map_or(&[], Vec::as_slice)
    }

    /// Every file listed, by directory then path.
    pub fn all(&self) -> impl Iterator<Item = &FoundFile> {
        self.dirs.values().flatten()
    }
}

/// Of `paths`, the files of a directory, those of the config `key`: named
/// for it, in any layer, or like a YAML file for it. A config name has one
/// scope across the app, so no other config declared in the directory has
/// the name.
pub fn named_for<'a>(paths: impl IntoIterator<Item = &'a Path>, key: &ConfigKey) -> Vec<&'a Path> {
    paths
        .into_iter()
        .filter(|path| {
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            match classify(file_name) {
                Some((name, _, _)) => name == key.name,
                None => yaml_config(file_name).is_some_and(|name| name == key.name),
            }
        })
        .collect()
}

/// One config's files, as [`named_for`] picks them, that a name of a layer
/// is for (see [`classify`]), each with its layer and format, and the file
/// before it of the same layer, if one is: the first of a layer's files, by
/// format then path, is the one read, and each other one an error. Sorted by
/// layer, then format, then path.
fn by_layer<'a>(
    files: impl IntoIterator<Item = &'a FoundFile>,
) -> Vec<(Overlay, Format, &'a FoundFile, Option<&'a Path>)> {
    let mut classified: Vec<(Overlay, Format, &FoundFile)> = files
        .into_iter()
        .filter_map(|file| {
            let (_, overlay, format) = classify(file.path.file_name()?.to_str()?)?;
            Some((overlay, format, file))
        })
        .collect();
    classified.sort_by(|a, b| (&a.0, a.1, &a.2.path).cmp(&(&b.0, b.1, &b.2.path)));
    let mut first: BTreeMap<Overlay, &Path> = BTreeMap::new();
    classified
        .into_iter()
        .map(|(overlay, format, file)| {
            let before = first.get(&overlay).copied();
            if before.is_none() {
                first.insert(overlay.clone(), &file.path);
            }
            (overlay, format, file, before)
        })
        .collect()
}

/// What is said of the config files in a directory, `paths`, that are for no
/// config `declared` there: a name close to a declared config's, a likely
/// typo.
pub fn stray_files<'a>(
    paths: impl IntoIterator<Item = &'a Path>,
    declared: &[&ConfigKey],
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for path in paths {
        let Some((name, _, _)) = path.file_name().and_then(|n| n.to_str()).and_then(classify)
        else {
            continue;
        };
        if declared.iter().any(|k| k.name == name) {
            continue;
        }
        let names: Vec<&str> = declared.iter().map(|k| k.name.as_str()).collect();
        if let Some(close) = closest(&name, &names) {
            out.push(Diagnostic {
                severity: Severity::Warning,
                file: Some(path.to_path_buf()),
                position: None,
                config: None,
                message: format!(
                    "no config named `{name}` is declared here; did you mean `{close}`?"
                ),
            });
        }
    }
    out
}

/// One config's value for a target, and what is wrong with its files.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigResolution {
    pub config: ResolvedConfig,
    pub diagnostics: Vec<Diagnostic>,
}

/// One layer of one config's value.
struct Layer {
    rank: u8,
    overlay: Overlay,
    file: PathBuf,
    value: Value,
    /// Where the layer's nodes were written.
    positions: Positions,
}

/// The value of the config `decl` for `target`, layered from `files`: its
/// own, as [`named_for`] picks them. `dir` is where its files are, relative
/// to the app root, for saying where to set what no file does.
pub fn resolve_config(
    decl: &Decl,
    dir: &Path,
    files: &[&FoundFile],
    target: &Target,
) -> ConfigResolution {
    let env_name = Some(target.env_name.as_str()).filter(|n| !n.is_empty());
    let mut diagnostics = Vec::new();
    let mut broken = false;
    let mut layers: Vec<Layer> = Vec::new();

    for file in files {
        let Some(file_name) = file.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // A YAML file for a declared config would otherwise be silently
        // ignored.
        if classify(file_name).is_none() {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                file: Some(file.path.clone()),
                position: None,
                config: Some(decl.key.clone()),
                message: format!(
                    "config files must be TOML or JSON, not YAML; rename to `{}` or use `.json`",
                    file_name.replace(".yaml", ".toml").replace(".yml", ".toml")
                ),
            });
            broken = true;
        }
    }

    for (overlay, format, file, before) in by_layer(files.iter().copied()) {
        let rank = match &overlay {
            Overlay::Base => 0,
            Overlay::EnvType(t) => match EnvType::parse(t) {
                Some(t) if t == target.env_type => 1,
                Some(_) => continue,
                None => {
                    diagnostics.push(Diagnostic {
                        severity: Severity::Error,
                        file: Some(file.path.clone()),
                        position: None,
                        config: Some(decl.key.clone()),
                        message: format!(
                            "unknown environment type `{t}`; use one of {}, `@<name>` for a \
                             specific environment, or `user` for local overrides",
                            EnvType::ALL.map(EnvType::as_str).join(", ")
                        ),
                    });
                    continue;
                }
            },
            Overlay::EnvName(env) if Some(env.as_str()) == env_name => 2,
            Overlay::EnvName(_) => continue,
            // Above Encore Cloud's layer, which sits between.
            Overlay::User if target.user_override => 4,
            Overlay::User => continue,
        };

        if let Some(first) = before {
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                file: Some(file.path.clone()),
                position: None,
                config: Some(decl.key.clone()),
                message: format!(
                    "duplicate layer for config `{}` (already defined in {}); keep only one",
                    decl.key.name,
                    file_name(first)
                ),
            });
            broken = true;
            continue;
        }

        let parsed = match &file.text {
            Ok(text) => parse(format, text),
            Err(message) => Err(ParseError {
                message: message.clone(),
                position: None,
            }),
        };
        match parsed {
            Ok(parsed) => layers.push(Layer {
                rank,
                overlay,
                file: file.path.clone(),
                value: parsed.value,
                positions: parsed.positions,
            }),
            Err(err) => {
                diagnostics.push(Diagnostic {
                    severity: Severity::Error,
                    file: Some(file.path.clone()),
                    position: err.position,
                    config: Some(decl.key.clone()),
                    message: err.message,
                });
                broken = true;
            }
        }
    }

    layers.sort_by_key(|l| l.rank);
    let mut valid = !broken;
    let mut value = Value::Object(Map::new());
    let mut origins = BTreeMap::new();
    for (i, layer) in layers.iter().enumerate() {
        for err in validate(&decl.schema, &layer.value, Mode::Layer) {
            valid = false;
            diagnostics.push(Diagnostic {
                severity: Severity::Error,
                file: Some(layer.file.clone()),
                position: layer.positions.nearest(&err.pointer),
                config: Some(decl.key.clone()),
                message: err.to_string(),
            });
        }
        record_origins(&mut origins, &value, &layer.value, "", i, &layer.positions);
        merge_patch(&mut value, &layer.value);
    }
    if valid {
        for err in validate(&decl.schema, &value, Mode::Full) {
            valid = false;
            diagnostics.push(missing(decl, &layers, &err, dir));
        }
    }
    sort(&mut diagnostics);
    ConfigResolution {
        config: ResolvedConfig {
            key: decl.key.clone(),
            value,
            valid,
            layers: layers
                .into_iter()
                .map(|l| LayerSource {
                    file: l.file,
                    overlay: l.overlay,
                    value: l.value,
                    positions: l.positions,
                })
                .collect(),
            origins,
        },
        diagnostics,
    }
}

/// Where `key`'s files are, relative to the app root: what a diagnostic
/// says to write a missing value in.
fn relative_dir(app_root: &Path, services: &[ServiceDir], key: &ConfigKey) -> PathBuf {
    match &key.service {
        None => PathBuf::new(),
        Some(svc) => services
            .iter()
            .find(|s| &s.name == svc)
            .map(|s| s.dir.strip_prefix(app_root).unwrap_or(&s.dir).to_path_buf())
            .unwrap_or_default(),
    }
}

/// Every declared config's value for `target`, from the files `listing`
/// read.
pub fn resolve(
    listing: &Listing,
    app_root: &Path,
    services: &[ServiceDir],
    decls: &[Decl],
    target: &Target,
) -> Resolution {
    let mut diagnostics = Vec::new();
    let mut configs = Vec::new();
    let dirs = dirs_of(app_root, services, decls);
    for (dir, declared) in &dirs {
        let keys: Vec<&ConfigKey> = declared.iter().map(|d| &d.key).collect();
        let paths = || listing.files(dir).iter().map(|f| f.path.as_path());
        diagnostics.extend(stray_files(paths(), &keys));
        for decl in declared {
            let mine = named_for(paths(), &decl.key);
            let files: Vec<&FoundFile> = listing
                .files(dir)
                .iter()
                .filter(|f| mine.contains(&f.path.as_path()))
                .collect();
            let resolved = resolve_config(
                decl,
                &relative_dir(app_root, services, &decl.key),
                &files,
                target,
            );
            diagnostics.extend(resolved.diagnostics);
            configs.push(resolved.config);
        }
    }
    // A service's config whose service has no directory has no files, and
    // is checked as what the code defaults to.
    for decl in decls {
        if config_dir(app_root, services, &decl.key).is_none() {
            let resolved = resolve_config(
                decl,
                &relative_dir(app_root, services, &decl.key),
                &[],
                target,
            );
            diagnostics.extend(resolved.diagnostics);
            configs.push(resolved.config);
        }
    }
    // In the order they are declared.
    configs.sort_by_key(|c| decls.iter().position(|d| d.key == c.key));
    Resolution::new(configs, diagnostics)
}

/// Records where `patch`, about to be merged onto `before` at `at`, sets
/// values: what it replaces or deletes loses its origin, and each leaf it
/// writes gets layer `layer`.
fn record_origins(
    origins: &mut BTreeMap<String, Origin>,
    before: &Value,
    patch: &Value,
    at: &str,
    layer: usize,
    positions: &Positions,
) {
    // Only objects can have origins below them. Descendants form one
    // contiguous range of JSON pointers: '/' is followed by '0' in byte
    // order, and slashes within a key are escaped.
    fn forget_children(origins: &mut BTreeMap<String, Origin>, at: &str, before: &Value) {
        if before.is_object() {
            let children = format!("{at}/")..format!("{at}0");
            origins.extract_if(children, |_, _| true).for_each(drop);
        }
    }

    match patch {
        // An empty object merges nothing onto an object.
        Value::Object(members) if members.is_empty() && before.is_object() => {}
        Value::Object(members) if !members.is_empty() => {
            let before = match before {
                Value::Object(_) => before,
                _ => {
                    origins.remove(at);
                    &Value::Null
                }
            };
            for (key, value) in members {
                let here = pointer::push(at, key);
                let below = before.get(key).unwrap_or(&Value::Null);
                if value.is_null() {
                    origins.remove(&here);
                    forget_children(origins, &here, below);
                } else {
                    record_origins(origins, below, value, &here, layer, positions);
                }
            }
        }
        _ => {
            forget_children(origins, at, before);
            origins.insert(
                at.to_string(),
                Origin {
                    layer,
                    position: positions.get(at),
                },
            );
        }
    }
}

/// Which environments a check covered, and what it found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Check {
    /// What was checked, as [`Environment::label`] says it.
    pub environments: Vec<String>,
    /// Each problem once, with the environments it is a problem in.
    pub diagnostics: Vec<(Diagnostic, Vec<String>)>,
}

impl Check {
    pub fn is_valid(&self) -> bool {
        !self
            .diagnostics
            .iter()
            .any(|(d, _)| d.severity == Severity::Error)
    }
}

/// One set of layers a check resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Environment {
    /// An environment of a type, without a name overlay: the user overrides
    /// apply to `local`, as on `encore run`.
    Type(EnvType),
    /// The environment of a name, with its `@<name>` overlays. The files
    /// don't say its type, so it is checked as each type it may have, and
    /// what is wrong with it is what is wrong whichever it has.
    Name(String),
}

/// The types an environment with a name of its own may have: Encore Cloud's.
/// `encore run` and `encore test` are checked as their types.
pub const NAMED_TYPES: [EnvType; 3] = [EnvType::Development, EnvType::Preview, EnvType::Production];

impl Environment {
    pub fn label(&self) -> String {
        match self {
            Environment::Type(t) => t.as_str().to_string(),
            Environment::Name(n) => format!("@{n}"),
        }
    }

    /// The targets this environment is checked as: its type's, with the
    /// user overrides applying to `local` as on `encore run`, or each type a
    /// named environment may have, with its name's overlays.
    pub fn targets(&self) -> Vec<Target> {
        match self {
            Environment::Type(t) => vec![Target {
                env_type: *t,
                env_name: String::new(),
                user_override: *t == EnvType::Local,
            }],
            Environment::Name(n) => NAMED_TYPES
                .into_iter()
                .map(|t| Target {
                    env_type: t,
                    env_name: n.clone(),
                    user_override: false,
                })
                .collect(),
        }
    }
}

/// The environments a check covers: each environment type, and each
/// environment in `env_names` (see [`env_names`]).
pub fn environments(env_names: Vec<String>) -> Vec<Environment> {
    let mut out: Vec<Environment> = EnvType::ALL.map(Environment::Type).to_vec();
    out.extend(env_names.into_iter().map(Environment::Name));
    out
}

/// Checks the app's config files for every environment they could be used
/// in: each environment type, and each environment an `@<name>` overlay is
/// written for. Every config file that applies anywhere is read.
pub fn check(listing: &Listing, app_root: &Path, services: &[ServiceDir], decls: &[Decl]) -> Check {
    let names = env_names(listing.all().map(|f| f.path.as_path()), decls);
    check_with(&environments(names), decls, |target| {
        resolve(listing, app_root, services, decls, target)
    })
}

/// A check of `environments`, each target's values resolved by `resolve`.
pub fn check_with(
    environments: &[Environment],
    decls: &[Decl],
    mut resolve: impl FnMut(&Target) -> Resolution,
) -> Check {
    let mut out = Check::default();
    for env in environments {
        let label = env.label();
        let resolutions: Vec<Resolution> = env.targets().iter().map(&mut resolve).collect();
        let diagnostics = match env {
            Environment::Type(_) => resolutions
                .into_iter()
                .next()
                .map(|r| r.diagnostics)
                .unwrap_or_default(),
            Environment::Name(_) => resolve_named(decls, &resolutions),
        };
        for d in diagnostics {
            match out.diagnostics.iter_mut().find(|(seen, _)| *seen == d) {
                Some((_, envs)) => envs.push(label.clone()),
                None => out.diagnostics.push((d, vec![label.clone()])),
            }
        }
        out.environments.push(label);
    }
    out
}

/// What is wrong in a named environment whichever of [`NAMED_TYPES`] it has,
/// given its `resolutions` as each: what every type finds. A config that no
/// type makes valid is wrong either way, so if the types find nothing in
/// common about it, it gets what each of them finds.
fn resolve_named(decls: &[Decl], resolutions: &[Resolution]) -> Vec<Diagnostic> {
    let (first, rest) = resolutions.split_first().expect("there are named types");
    let mut out: Vec<Diagnostic> = first
        .diagnostics
        .iter()
        .filter(|d| rest.iter().all(|r| r.diagnostics.contains(d)))
        .cloned()
        .collect();
    for decl in decls {
        let about = |d: &&Diagnostic| d.config.as_ref() == Some(&decl.key);
        let valid_somewhere = resolutions
            .iter()
            .any(|r| r.get(&decl.key).is_some_and(|c| c.valid));
        if valid_somewhere
            || out
                .iter()
                .filter(about)
                .any(|d| d.severity == Severity::Error)
        {
            continue;
        }
        for d in resolutions
            .iter()
            .flat_map(|r| &r.diagnostics)
            .filter(about)
        {
            if !out.contains(d) {
                out.push(d.clone());
            }
        }
    }
    sort(&mut out);
    out
}

/// One file of a config, of any layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigFile {
    pub key: ConfigKey,
    pub path: PathBuf,
    pub overlay: Overlay,
    pub format: Format,
    /// Why the config's value is not read from it, if it is not: what
    /// editing it would not change.
    pub unread: Option<Unread>,
}

/// Why a file named for a config is not read as one of its layers, as
/// [`resolve`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unread {
    /// The file named has the same layer, and is read instead.
    LayerIn(PathBuf),
}

/// Every file of every declared config `listing` read, of every layer and
/// environment, sorted by config then path, each with whether [`resolve`]
/// reads it. A file for no declared config is left out.
pub fn config_files(
    listing: &Listing,
    app_root: &Path,
    services: &[ServiceDir],
    decls: &[Decl],
) -> Vec<ConfigFile> {
    let mut out = Vec::new();
    for (dir, declared) in dirs_of(app_root, services, decls) {
        for decl in &declared {
            let named = listing.files(&dir).iter().filter(|f| {
                f.path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(classify)
                    .is_some_and(|(name, _, _)| name == decl.key.name)
            });
            for (overlay, format, file, before) in by_layer(named) {
                out.push(ConfigFile {
                    key: decl.key.clone(),
                    path: file.path.clone(),
                    overlay,
                    format,
                    unread: before.map(|p| Unread::LayerIn(p.to_path_buf())),
                });
            }
        }
    }
    out.sort_by(|a, b| (&a.key, &a.path).cmp(&(&b.key, &b.path)));
    out
}

/// The environment names config files, `paths`, have `@<name>` overlays of
/// a declared config for, sorted.
pub fn env_names<'a>(paths: impl IntoIterator<Item = &'a Path>, decls: &[Decl]) -> Vec<String> {
    let mut names: Vec<String> = paths
        .into_iter()
        .filter_map(|path| match classify(path.file_name()?.to_str()?)? {
            (name, Overlay::EnvName(env), _) if decls.iter().any(|d| d.key.name == name) => {
                Some(env)
            }
            _ => None,
        })
        .collect();
    names.sort();
    names.dedup();
    names
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// What to say when the merged value fails, which is usually something no
/// layer set: point at the deepest place a layer did write, or else say which
/// file, in `dir` (relative to the app root), to write it in.
fn missing(decl: &Decl, layers: &[Layer], err: &crate::ValidationError, dir: &Path) -> Diagnostic {
    let located = layers.iter().rev().find_map(|l| {
        let parent = pointer::parent(&err.pointer).unwrap_or("");
        l.positions
            .get(&err.pointer)
            .or_else(|| l.positions.get(parent))
            .map(|p| (l.file.clone(), p))
    });
    match located {
        Some((file, position)) => Diagnostic {
            severity: Severity::Error,
            file: Some(file),
            position: Some(position),
            config: Some(decl.key.clone()),
            message: err.to_string(),
        },
        None => {
            let file = dir.join(format!("{}{SUFFIX}.toml", decl.key.name));
            Diagnostic {
                severity: Severity::Error,
                file: None,
                position: None,
                config: Some(decl.key.clone()),
                message: format!("config `{}`: {err}; set it in {}", decl.key, file.display()),
            }
        }
    }
}

/// The name in `names` close enough to `name` to be what was meant.
fn closest<'a>(name: &str, names: &[&'a str]) -> Option<&'a str> {
    names
        .iter()
        .map(|n| (distance(name, n), *n))
        .filter(|(d, n)| *d > 0 && *d <= 2.max(n.len() / 4))
        .min()
        .map(|(_, n)| n)
}

fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.to_lowercase().chars().collect();
    let b: Vec<char> = b.to_lowercase().chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests;
