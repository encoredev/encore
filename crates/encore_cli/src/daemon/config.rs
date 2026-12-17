//! App config values for local runs, tests and exec: the declarations the
//! metadata carries, resolved from the app's config files (see
//! [`encore_appconfig::files`]) into the values the runtime config hands each
//! process.
//!
//! - `encore run` resolves for the `local` environment type, with the user
//!   overrides (`<name>.user.config.toml`, gitignored) over the files, and
//!   keeps a live file current
//!   ([`ConfigsForRun`]): a running service picks a new value up from it
//!   without restarting, so an edit to a config file never rebuilds or
//!   restarts anything. The run's parse session holds the config files as
//!   inputs and resolves them (see [`encore_parser::config_values`]), so an
//!   edit to one reaches the live file as a source edit reaches the parse.
//! - `encore test` resolves for the `test` environment type, without the
//!   user overrides, so a test sees the same values on every machine.
//! - `encore exec` resolves as `encore run` does — it acts on the app's
//!   primary infrastructure, as a developer's run would — but gets no live
//!   file: it is a one-off process.
//!
//! - `encore build --metadata-out` resolves for every environment a deployer
//!   may deploy the build to ([`deployable`]), without the user overrides.
//!
//! A one-off process, and anything else without a session to ask, reads the
//! same files the same way ([`resolve`]).
//!
//! Every declared config is given to every process: a service's own configs
//! are told apart by their `service`, which the runtime looks up against the
//! service it hosts. That is what the test process, which hosts them all,
//! needs anyway, and it costs a run process nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use encore_appconfig::files::{
    self, Check, ConfigKey, Decl, Diagnostic, EnvType, Listing, Resolution, ServiceDir, Severity,
    Target,
};
use encore_appconfig::live::{self, LiveConfig, LiveFile};
use encore_lib::runtimepb::AppConfig;
use encore_lib::{buildpb, metapb};
use encore_parser::AppProto;
use serde_json::Value;

/// What `encore run` resolves for.
pub fn run_target() -> Target {
    Target {
        env_type: EnvType::Local,
        env_name: "local".to_string(),
        user_override: true,
    }
}

/// What `encore test` resolves for.
pub fn test_target() -> Target {
    Target {
        env_type: EnvType::Test,
        env_name: "test".to_string(),
        user_override: false,
    }
}

/// What `encore exec` resolves for: the same values as a run.
pub fn exec_target() -> Target {
    run_target()
}

/// The configs the app declares, each with its schema. A config whose schema
/// is not JSON — which the parser never renders — is left out.
pub fn decls(meta: &AppProto) -> Vec<Decl> {
    let Some(resources) = meta.data.resources.as_ref() else {
        return Vec::new();
    };
    let mut out: Vec<Decl> = resources
        .configs
        .values()
        .filter_map(|config| {
            let schema = serde_json::from_str(&config.json_schema).ok()?;
            Some(Decl {
                key: key_of(config),
                schema,
            })
        })
        .collect();
    out.sort_by(|a, b| a.key.cmp(&b.key));
    out
}

/// Which config `config` is: a service's own, or one of the app's.
pub(crate) fn key_of(config: &metapb::Config) -> ConfigKey {
    use metapb::config::Scope;
    let service = match &config.scope {
        Some(Scope::Local(local)) => Some(local.service.clone()),
        Some(Scope::Shared(_) | Scope::Global(_)) | None => None,
    };
    ConfigKey {
        service,
        name: config.name.clone(),
    }
}

/// The services the config keyed `id` in `resources` is given to, as an app
/// secret of its scope is: a service's own config its service, a global one
/// every service (`"*"`), and a shared one the services whose code reads it,
/// sorted (none if none does).
fn given_to(resources: &metapb::Resources, id: &str, config: &metapb::Config) -> Vec<String> {
    use metapb::config::Scope;
    match &config.scope {
        Some(Scope::Local(local)) => vec![local.service.clone()],
        Some(Scope::Global(_)) => vec![encore_lib::runtimepb::EVERY_SERVICE.to_string()],
        Some(Scope::Shared(_)) | None => {
            let mut readers: Vec<String> = resources
                .services
                .values()
                .filter(|svc| {
                    svc.def
                        .as_ref()
                        .and_then(|def| def.resource_usage.as_ref())
                        .is_some_and(|usage| usage.configs.iter().any(|c| c.config == id))
                })
                .map(|svc| svc.name.clone())
                .collect();
            readers.sort();
            readers
        }
    }
}

/// Where each service's files are: the directory of its `encore.service.json`.
pub fn service_dirs(meta: &AppProto) -> Vec<ServiceDir> {
    let (Some(resources), Some(index)) = (
        meta.data.resources.as_ref(),
        meta.repo.source_index.as_ref(),
    ) else {
        return Vec::new();
    };
    let mut out: Vec<ServiceDir> = resources
        .services
        .iter()
        .filter_map(|(name, svc)| {
            let root = svc.def.as_ref()?.root_dir.as_ref()?;
            Some(ServiceDir {
                name: name.clone(),
                dir: encore_parser::source_index::resolve(index, root)?,
            })
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The config files of the app at `app_root` as `meta` declares its
/// configs, read from disk as a parse session lists them.
pub fn listing(app_root: &Path, meta: &AppProto) -> (Listing, Vec<ServiceDir>, Vec<Decl>) {
    let (services, decls) = (service_dirs(meta), decls(meta));
    let listing = encore_parser::config_values::read_listing(app_root, &services, &decls);
    (listing, services, decls)
}

/// Resolves every declared config's value for `target`, from the files as
/// they are on disk.
pub fn resolve(app_root: &Path, meta: &AppProto, target: &Target) -> Resolution {
    if decls(meta).is_empty() {
        return Resolution::default();
    }
    let (listing, services, decls) = listing(app_root, meta);
    files::resolve(&listing, app_root, &services, &decls, target)
}

/// What is wrong with the config files on disk in every environment they
/// could be used in.
pub fn check(app_root: &Path, meta: &AppProto) -> Check {
    let (listing, services, decls) = listing(app_root, meta);
    files::check(&listing, app_root, &services, &decls)
}

/// Every file of every declared config on disk.
pub fn config_files(app_root: &Path, meta: &AppProto) -> Vec<files::ConfigFile> {
    let (listing, services, decls) = listing(app_root, meta);
    files::config_files(&listing, app_root, &services, &decls)
}

/// The runtime config's entries for `values`, with each config's schema from
/// the metadata. A value for a config the metadata no longer declares is left
/// out.
pub fn app_configs(meta: &AppProto, values: &BTreeMap<ConfigKey, Value>) -> Vec<AppConfig> {
    keyed_app_configs(meta, values)
        .into_iter()
        .map(|(_, config)| config)
        .collect()
}

/// Runtime config entries, each with the key of the config it is a value of.
pub type KeyedAppConfigs = Vec<(ConfigKey, AppConfig)>;

/// [`app_configs`], each with the key of the config it is a value of: a
/// service's own config names its service there, which the entry's
/// `services` doesn't tell apart from a shared config only that service reads.
fn keyed_app_configs(meta: &AppProto, values: &BTreeMap<ConfigKey, Value>) -> KeyedAppConfigs {
    keyed_declared(&meta.data)
        .into_iter()
        .filter_map(|(key, mut config)| {
            let value = values.get(&key)?;
            config.value = serde_json::to_vec(value).expect("a JSON value serializes");
            Some((key, config))
        })
        .collect()
}

/// Every config the app declares, with its schema, the services it is given
/// to and no value: what an image's container spec carries, for the supervisor
/// to give the values a self-hosted environment's infra config holds their
/// schemas and services.
pub fn declared(meta: &metapb::Data) -> Vec<AppConfig> {
    keyed_declared(meta)
        .into_iter()
        .map(|(_, config)| config)
        .collect()
}

/// [`declared`], each with its key, the app's configs first, then each
/// service's, by name.
fn keyed_declared(meta: &metapb::Data) -> Vec<(ConfigKey, AppConfig)> {
    let Some(resources) = meta.resources.as_ref() else {
        return Vec::new();
    };
    let mut out: Vec<(ConfigKey, AppConfig)> = resources
        .configs
        .iter()
        .map(|(id, config)| {
            let key = key_of(config);
            let entry = AppConfig {
                rid: format!("config:{key}"),
                encore_name: config.name.clone(),
                services: given_to(resources, id, config),
                json_schema: config.json_schema.clone(),
                value: Vec::new(),
            };
            (key, entry)
        })
        .collect();
    out.sort_by(|(a, _), (b, _)| (&a.service, &a.name).cmp(&(&b.service, &b.name)));
    out
}

/// The values a resolution gives every config, valid or not: what a process
/// that keeps no earlier values (a test, an exec) is given. An invalid value is
/// given as it is, so the runtime refuses to start with its own explanation
/// rather than reading a value nobody wrote.
pub fn values(resolution: &Resolution) -> BTreeMap<ConfigKey, Value> {
    resolution
        .configs
        .iter()
        .map(|c| (c.key.clone(), c.value.clone()))
        .collect()
}

/// The runtime config entries for a one-off process — a test run, an exec —
/// resolved for `target`, with the warnings to show. Refused, with every error
/// rendered, if any value is wrong: the process's runtime would refuse to
/// start anyway, and this way the developer is told where.
pub fn for_process(
    app_root: &Path,
    meta: &AppProto,
    target: &Target,
) -> Result<(Vec<AppConfig>, Vec<String>), String> {
    let (entries, warnings) = keyed_for_process(app_root, meta, target)?;
    Ok((entries.into_iter().map(|(_, c)| c).collect(), warnings))
}

/// [`for_process`], each entry with the key of its config: a service's own
/// config names its service there, as an infra config's entry does.
pub fn keyed_for_process(
    app_root: &Path,
    meta: &AppProto,
    target: &Target,
) -> Result<(KeyedAppConfigs, Vec<String>), String> {
    let resolution = resolve(app_root, meta, target);
    let errors = errors(&resolution);
    if !errors.is_empty() {
        return Err(format!("invalid config:\n{}", errors.join("\n")));
    }
    let warnings = resolution
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Warning)
        .map(|d| render(d).1)
        .collect();
    Ok((keyed_app_configs(meta, &values(&resolution)), warnings))
}

/// Why `resolution`'s values can't be used, each rendered whole: empty when
/// they can.
fn errors(resolution: &Resolution) -> Vec<String> {
    let mut lines: Vec<String> = resolution
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| render(d).1)
        .collect();
    if lines.is_empty() && !resolution.is_valid() {
        lines.push("a config value is invalid".to_string());
    }
    lines
}

/// Every value a deployer can give the configs of the app at `app_root`, from
/// the files on disk, for `encore build --metadata-out` (see
/// [`buildpb::ConfigValues`]): a target for each environment type a deployer
/// deploys to ([`files::NAMED_TYPES`]), without a name overlay and with each
/// name the files have `@<name>` overlays for. A target whose values are wrong
/// carries the errors instead of values, so a deploy to it is refused and
/// deploys to the others are not. `None` when the app declares no configs.
pub fn deployable(app_root: &Path, meta: &AppProto) -> Option<buildpb::ConfigValues> {
    if decls(meta).is_empty() {
        return None;
    }
    let (listing, services, decls) = listing(app_root, meta);
    let names = files::env_names(listing.all().map(|f| f.path.as_path()), &decls);
    Some(deployable_with(app_root, &decls, names, |target| {
        files::resolve(&listing, app_root, &services, &decls, target)
    }))
}

/// [`deployable`]'s values for the environments named `names` and the unnamed
/// ones, each resolved by `resolve`: from a parse session's files, for a
/// build that must write the values of the files its code was built from.
/// `decls` are the configs the app declares, whose schemas say which fields
/// read a secret; the files' paths are written relative to `app_root`.
pub fn deployable_with(
    app_root: &Path,
    decls: &[Decl],
    names: Vec<String>,
    resolve: impl Fn(&Target) -> Resolution,
) -> buildpb::ConfigValues {
    // The files may be found under the app's real path, as a parse keyed by
    // it has them, rather than `app_root`, which a symlink may name: either
    // way, a path written must be the app's, not this machine's.
    let canonical = encore_lib::paths::canonicalize(app_root).ok();
    let roots: Vec<&Path> = std::iter::once(app_root)
        .chain(canonical.as_deref())
        .collect();
    let mut targets = Vec::new();
    for env_name in std::iter::once(String::new()).chain(names) {
        for env_type in files::NAMED_TYPES {
            let target = Target {
                env_type,
                env_name: env_name.clone(),
                user_override: false,
            };
            let resolution = resolve(&target);
            let errors = errors(&resolution);
            let values = match errors.is_empty() {
                true => values(&resolution)
                    .into_iter()
                    .map(|(key, value)| buildpb::ConfigValue {
                        name: key.name,
                        service: key.service,
                        value: serde_json::to_vec(&value).expect("a JSON value serializes"),
                    })
                    .collect(),
                false => Vec::new(),
            };
            targets.push(buildpb::ConfigTarget {
                env_type: env_type.as_str().to_string(),
                env_name: target.env_name,
                values,
                errors,
                sources: sources(&roots, decls, &resolution),
                diagnostics: diagnostics(&roots, &resolution),
            });
        }
    }
    buildpb::ConfigValues { targets }
}

/// `file` relative to the first of `roots` (the app's root, as named and as
/// its real path) it is under, `/`-separated whatever the platform: a
/// deployer reads it elsewhere, as a path in the app's repository. As it is
/// when it is under none.
fn app_relative(roots: &[&Path], file: &Path) -> String {
    match roots.iter().find_map(|root| file.strip_prefix(root).ok()) {
        Some(rel) => rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
        None => file.to_string_lossy().into_owned(),
    }
}

/// What `resolution` finds wrong, structured, with files relative to the
/// app's root (see [`app_relative`]), as `errors` renders its errors: a
/// deployer can show each beside the file and config it is about.
fn diagnostics(roots: &[&Path], resolution: &Resolution) -> Vec<buildpb::ConfigDiagnostic> {
    resolution
        .diagnostics
        .iter()
        .map(|d| buildpb::ConfigDiagnostic {
            warning: d.severity == Severity::Warning,
            message: d.message.clone(),
            file: d
                .file
                .as_deref()
                .map(|f| app_relative(roots, f))
                .unwrap_or_default(),
            line: d.position.map_or(0, |p| p.line),
            column: d.position.map_or(0, |p| p.column),
            config: d
                .config
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
        })
        .collect()
}

/// Where each config's value in `resolution` comes from, sorted as its values
/// are: the files it is layered from, and which one set each field. What a
/// file writes into a field that reads a secret is redacted, as the daemon's
/// config inspection does: config never sets one, but what was written there
/// may be the secret itself, and this leaves the machine with the build.
fn sources(
    roots: &[&Path],
    decls: &[Decl],
    resolution: &Resolution,
) -> Vec<buildpb::ConfigSources> {
    use buildpb::config_layer::Kind;
    let origin = |pointer: &str, layer: usize, at: Option<files::Position>| buildpb::ConfigOrigin {
        pointer: pointer.to_string(),
        layer: layer as u32,
        line: at.map_or(0, |p| p.line),
        column: at.map_or(0, |p| p.column),
    };
    let mut configs: Vec<_> = resolution
        .configs
        .iter()
        .filter(|c| !c.layers.is_empty())
        .collect();
    configs.sort_by(|a, b| a.key.cmp(&b.key));
    configs
        .into_iter()
        .map(|config| {
            let fields = decls
                .iter()
                .find(|d| d.key == config.key)
                .map(|d| encore_appconfig::secrets::secret_fields(&d.schema))
                .unwrap_or_default();
            let layers = config
                .layers
                .iter()
                .enumerate()
                .map(|(i, layer)| {
                    let (kind, environment) = match &layer.overlay {
                        files::Overlay::Base => (Kind::Base, String::new()),
                        files::Overlay::EnvType(t) => (Kind::EnvType, t.clone()),
                        files::Overlay::EnvName(n) => (Kind::EnvName, n.clone()),
                        // No build applies the user override.
                        files::Overlay::User => (Kind::Unspecified, String::new()),
                    };
                    let value = encore_appconfig::secrets::redacted(&layer.value, &fields);
                    buildpb::ConfigLayer {
                        file: app_relative(roots, &layer.file),
                        kind: kind as i32,
                        environment,
                        value: serde_json::to_vec(&value).expect("a JSON value serializes"),
                        origins: layer
                            .leaves()
                            .into_iter()
                            .map(|(pointer, at)| origin(&pointer, i, at))
                            .collect(),
                    }
                })
                .collect();
            buildpb::ConfigSources {
                name: config.key.name.clone(),
                service: config.key.service.clone(),
                layers,
                origins: config
                    .origins
                    .iter()
                    .map(|(pointer, o)| origin(pointer, o.layer, o.position))
                    .collect(),
            }
        })
        .collect()
}

/// A diagnostic as the run shows it: one line, and the whole of it.
pub fn render(diagnostic: &Diagnostic) -> (String, String) {
    let rendered = match &diagnostic.config {
        Some(key) if diagnostic.file.is_some() => format!("{diagnostic} (config `{key}`)"),
        _ => diagnostic.to_string(),
    };
    let summary = rendered.lines().next().unwrap_or_default().to_string();
    (summary, rendered)
}

/// An `encore run`'s config values: as the run's parse session resolves them
/// after every parse and every edit to a config file, kept current in a live
/// file its services watch.
///
/// A config whose value is invalid keeps the last valid one it had, so a
/// half-finished edit never reaches a running service; a service starting
/// while it is invalid, with no valid value before it, is given the invalid
/// one, which its runtime refuses with the reason.
pub struct ConfigsForRun {
    live_path: PathBuf,
    state: Mutex<RunState>,
}

#[derive(Default)]
struct RunState {
    /// The last resolution successfully applied to this run. Don't keep
    /// its source layers alive after the parser and revisions drop it.
    applied: Weak<Resolution>,
    /// The last valid value of each config.
    good: BTreeMap<ConfigKey, Value>,
    /// The latest value of each config, valid or not.
    latest: BTreeMap<ConfigKey, Value>,
    /// What the live file was last written with, if it has been.
    written: Option<Vec<LiveConfig>>,
    revision: u64,
    /// The diagnostics of the latest resolution.
    diagnostics: Vec<Diagnostic>,
}

impl std::fmt::Debug for ConfigsForRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigsForRun")
            .field("live_path", &self.live_path)
            .finish_non_exhaustive()
    }
}

/// What a [`ConfigsForRun::refresh`] found.
#[derive(Debug, Default)]
pub struct Refresh {
    /// Every diagnostic of the resolution, when they differ from the last
    /// refresh's; `None` when they are the same.
    pub diagnostics: Option<Vec<Diagnostic>>,
    /// The configs whose value running services now have anew.
    pub updated: Vec<ConfigKey>,
    /// Why the live file could not be written, if it could not.
    pub write_error: Option<String>,
}

impl ConfigsForRun {
    /// The configs of the app at `app_root`, with their live file where
    /// [`live_path`] says.
    pub fn new(app_root: &Path) -> Self {
        Self::with_live_path(live_path(app_root))
    }

    pub fn with_live_path(live_path: PathBuf) -> Self {
        Self {
            live_path,
            state: Mutex::new(RunState::default()),
        }
    }

    /// The live file the services' runtime configs name.
    pub fn live_path(&self) -> &Path {
        &self.live_path
    }

    /// Takes `resolution`, the configs' values as resolved for [`run_target`]
    /// now, and rewrites the live file if what it would hold changed.
    pub fn refresh(&self, resolution: &Arc<Resolution>) -> Refresh {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let current = Arc::downgrade(resolution);
        if state.applied.ptr_eq(&current) {
            return Refresh::default();
        }
        let mut out = Refresh::default();
        if state.diagnostics != resolution.diagnostics {
            state.diagnostics = resolution.diagnostics.clone();
            out.diagnostics = Some(resolution.diagnostics.clone());
        }

        let declared: Vec<&ConfigKey> = resolution.configs.iter().map(|c| &c.key).collect();
        state.good.retain(|k, _| declared.contains(&k));
        state.latest.clear();
        for config in &resolution.configs {
            state
                .latest
                .insert(config.key.clone(), config.value.clone());
            if config.valid && state.good.get(&config.key) != Some(&config.value) {
                state.good.insert(config.key.clone(), config.value.clone());
                out.updated.push(config.key.clone());
            }
        }

        let configs: Vec<LiveConfig> = state
            .good
            .iter()
            .map(|(key, value)| LiveConfig {
                name: key.name.clone(),
                service: key.service.clone(),
                value: value.clone(),
            })
            .collect();
        // Nothing to write for an app without configs that never had any.
        let unchanged = match &state.written {
            Some(written) => *written == configs,
            None => configs.is_empty(),
        };
        if !unchanged {
            state.revision += 1;
            let file = LiveFile {
                revision: state.revision.to_string(),
                configs: configs.clone(),
            };
            match live::write(&self.live_path, &file) {
                Ok(()) => state.written = Some(configs),
                Err(err) => {
                    out.write_error = Some(format!(
                        "could not write {}: {err}",
                        self.live_path.display()
                    ))
                }
            }
        }
        // A failed write must be retried even if the next parse shares
        // this resolution. The in-memory state has already changed.
        state.applied = if out.write_error.is_none() {
            current
        } else {
            Weak::new()
        };
        // Only what a running service will notice is an update: a value it
        // had no earlier one of is its first.
        if state.revision <= 1 {
            out.updated.clear();
        }
        out
    }

    /// The runtime config entries a service starting now is given: each
    /// config's last valid value, or its latest if it never had one.
    pub fn app_configs(&self, meta: &AppProto) -> Vec<AppConfig> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut values = state.latest.clone();
        values.extend(state.good.clone());
        app_configs(meta, &values)
    }

    /// Whether the latest resolution has errors.
    pub fn has_errors(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }
}

/// Where the live file of the app at `app_root` goes: in the user's cache,
/// named for the app's directory, since two checkouts of one app have config
/// files of their own.
pub fn live_path(app_root: &Path) -> PathBuf {
    use sha2::Digest;
    let root = encore_lib::paths::canonicalize(app_root).unwrap_or_else(|_| app_root.to_path_buf());
    let digest = sha2::Sha256::digest(root.to_string_lossy().as_bytes());
    // Tests keep out of the developer's cache.
    let cache = if cfg!(test) {
        std::env::temp_dir()
            .join("encore-test-cache")
            .join("encore")
    } else {
        encore_lib::paths::cache_dir().unwrap_or_else(|| std::env::temp_dir().join("encore"))
    };
    cache
        .join("config")
        .join(format!("{}.json", hex::encode(&digest[..12])))
}

#[cfg(test)]
pub(crate) mod tests {
    use encore_appconfig::schema::{Document, Property, Schema};
    use encore_lib::source_index::IndexBuilder;
    use serde_json::json;

    use super::*;

    fn schema() -> String {
        Document {
            root: Schema::Object(vec![Property::new(
                "max_items",
                Schema::Integer {
                    min: Some(1),
                    max: None,
                },
                true,
            )]),
            defs: Default::default(),
            description: None,
        }
        .to_json_string()
    }

    /// An app with a service `orders` at `<root>/orders`, declaring its own
    /// `checkout` and the shared `flags`.
    pub(crate) fn meta(root: &Path) -> AppProto {
        use metapb::config::{Scope, ServiceScope, SharedScope};
        let mut index = IndexBuilder::new();
        let root_dir = index.intern(root.join("orders"));
        let mut resources = metapb::Resources::default();
        resources.services.insert(
            "orders".into(),
            metapb::Service {
                name: "orders".into(),
                def: Some(metapb::ServiceDef {
                    root_dir,
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        resources.configs.insert(
            "orders.checkout".into(),
            metapb::Config {
                name: "checkout".into(),
                json_schema: schema(),
                scope: Some(Scope::Local(ServiceScope {
                    service: "orders".into(),
                })),
                ..Default::default()
            },
        );
        resources.configs.insert(
            "flags".into(),
            metapb::Config {
                name: "flags".into(),
                json_schema: r#"{"type":"object","properties":{"on":{"type":"boolean"}},"additionalProperties":false}"#.into(),
                scope: Some(Scope::Shared(SharedScope {})),
                ..Default::default()
            },
        );
        AppProto {
            data: metapb::Data {
                resources: Some(resources),
                ..Default::default()
            },
            repo: metapb::RepoInfo {
                source_index: Some(index.finish()),
                ..Default::default()
            },
        }
    }

    pub(crate) fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn metadata_becomes_declarations_and_service_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let meta = meta(dir.path());
        let decls = decls(&meta);
        let keys: Vec<String> = decls.iter().map(|d| d.key.to_string()).collect();
        assert_eq!(keys, vec!["flags", "orders.checkout"]);
        assert_eq!(decls[1].schema["required"], json!(["max_items"]));
        assert_eq!(
            service_dirs(&meta),
            vec![ServiceDir {
                name: "orders".into(),
                dir: dir.path().join("orders"),
            }]
        );
    }

    #[test]
    fn values_become_runtime_config_entries() {
        let dir = tempfile::tempdir().unwrap();
        let meta = meta(dir.path());
        write(dir.path(), "orders/checkout.config.toml", "max_items = 5\n");
        write(dir.path(), "flags.config.json", "{\"on\": true}");
        let resolution = resolve(dir.path(), &meta, &test_target());
        assert!(resolution.is_valid(), "{:?}", resolution.diagnostics);
        let entries = app_configs(&meta, &values(&resolution));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].rid, "config:flags");
        // A shared config no service's code reads is given to none.
        assert!(entries[0].services.is_empty());
        assert_eq!(entries[1].rid, "config:orders.checkout");
        assert_eq!(entries[1].services, ["orders"]);
        assert_eq!(entries[1].json_schema, schema());
        let value: Value = serde_json::from_slice(&entries[1].value).unwrap();
        assert_eq!(value, json!({"max_items": 5}));
    }

    #[test]
    fn a_run_keeps_the_last_valid_value_live() {
        let dir = tempfile::tempdir().unwrap();
        let meta = meta(dir.path());
        let live = dir.path().join("live/configs.json");
        let configs = ConfigsForRun::with_live_path(live.clone());
        let refresh = || configs.refresh(&Arc::new(resolve(dir.path(), &meta, &run_target())));
        write(dir.path(), "orders/checkout.config.toml", "max_items = 5\n");
        write(dir.path(), "flags.config.json", "{}");

        let first = refresh();
        assert_eq!(first.diagnostics, None);
        assert!(first.updated.is_empty(), "the first values are no update");
        let file = live::read(&live).unwrap();
        assert_eq!(file.revision, "1");
        assert_eq!(file.configs.len(), 2);

        // An invalid edit is reported, and the file keeps the valid value.
        write(dir.path(), "orders/checkout.config.toml", "max_items = 0\n");
        let broken = refresh();
        assert_eq!(broken.diagnostics.as_ref().map(Vec::len), Some(1));
        assert!(configs.has_errors());
        assert_eq!(live::read(&live).unwrap().revision, "1");
        let started: Value = serde_json::from_slice(&configs.app_configs(&meta)[1].value).unwrap();
        assert_eq!(started, json!({"max_items": 5}));

        // Fixed, it is live, and the diagnostics clear.
        write(dir.path(), "orders/checkout.config.toml", "max_items = 7\n");
        let fixed = refresh();
        assert_eq!(fixed.diagnostics, Some(Vec::new()));
        assert_eq!(fixed.updated.len(), 1);
        let file = live::read(&live).unwrap();
        assert_eq!(file.revision, "2");
        let checkout = file.configs.iter().find(|c| c.name == "checkout").unwrap();
        assert_eq!(checkout.service.as_deref(), Some("orders"));
        assert_eq!(checkout.value, json!({"max_items": 7}));

        // Nothing changed, nothing written.
        let again = refresh();
        assert_eq!(again.diagnostics, None);
        assert!(again.updated.is_empty());
        assert_eq!(live::read(&live).unwrap().revision, "2");
    }

    #[test]
    fn a_failed_live_write_retries_the_same_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let meta = meta(dir.path());
        write(dir.path(), "orders/checkout.config.toml", "max_items = 5\n");
        write(dir.path(), "flags.config.json", "{}");
        let resolution = Arc::new(resolve(dir.path(), &meta, &run_target()));
        let live = dir.path().join("live.json");
        let configs = ConfigsForRun::with_live_path(live.clone());

        std::fs::create_dir(&live).unwrap();
        assert!(configs.refresh(&resolution).write_error.is_some());
        std::fs::remove_dir(&live).unwrap();
        assert!(configs.refresh(&resolution).write_error.is_none());
        assert_eq!(live::read(&live).unwrap().configs.len(), 2);
    }

    #[test]
    fn a_one_off_process_is_refused_invalid_values_and_told_where() {
        let dir = tempfile::tempdir().unwrap();
        let meta = meta(dir.path());
        write(dir.path(), "orders/checkout.config.toml", "max_items = 2\n");
        write(
            dir.path(),
            "orders/checkout.test.config.toml",
            "max_items = 0\n",
        );
        // A user override is not a test's.
        write(
            dir.path(),
            "orders/checkout.user.config.toml",
            "max_items = 9\n",
        );
        let err = for_process(dir.path(), &meta, &test_target()).unwrap_err();
        assert!(err.contains("checkout.test.config.toml:1:1"), "{err}");
        assert!(err.contains("must be at least 1"), "{err}");

        write(
            dir.path(),
            "orders/checkout.test.config.toml",
            "max_items = 3\n",
        );
        let (entries, warnings) = for_process(dir.path(), &meta, &test_target()).unwrap();
        assert!(warnings.is_empty());
        let checkout = entries
            .iter()
            .find(|e| e.encore_name == "checkout")
            .unwrap();
        let value: Value = serde_json::from_slice(&checkout.value).unwrap();
        assert_eq!(value, json!({"max_items": 3}));

        // A run's target takes the user override.
        let (entries, _) = for_process(dir.path(), &meta, &exec_target()).unwrap();
        let checkout = entries
            .iter()
            .find(|e| e.encore_name == "checkout")
            .unwrap();
        let value: Value = serde_json::from_slice(&checkout.value).unwrap();
        assert_eq!(value, json!({"max_items": 9}));
    }

    #[test]
    fn a_deployer_gets_every_target_its_values_or_their_errors() {
        let dir = tempfile::tempdir().unwrap();
        let meta = meta(dir.path());
        // Only production sets the required `max_items`, and `@prod-eu`
        // whichever type it is.
        write(
            dir.path(),
            "orders/checkout.production.config.toml",
            "max_items = 5\n",
        );
        write(
            dir.path(),
            "orders/checkout.@prod-eu.config.toml",
            "max_items = 7\n",
        );
        // A user override is never a deployed environment's.
        write(
            dir.path(),
            "orders/checkout.user.config.toml",
            "max_items = 9\n",
        );

        let configs = deployable(dir.path(), &meta).unwrap();
        let targets: Vec<(&str, &str)> = configs
            .targets
            .iter()
            .map(|t| (t.env_type.as_str(), t.env_name.as_str()))
            .collect();
        assert_eq!(
            targets,
            [
                ("development", ""),
                ("preview", ""),
                ("production", ""),
                ("development", "prod-eu"),
                ("preview", "prod-eu"),
                ("production", "prod-eu"),
            ]
        );
        let target = |env_type: &str, env_name: &str| {
            configs
                .targets
                .iter()
                .find(|t| t.env_type == env_type && t.env_name == env_name)
                .unwrap()
        };
        let checkout = |t: &buildpb::ConfigTarget| -> Value {
            let v = t.values.iter().find(|v| v.name == "checkout").unwrap();
            assert_eq!(v.service.as_deref(), Some("orders"));
            serde_json::from_slice(&v.value).unwrap()
        };

        let development = target("development", "");
        assert!(development.values.is_empty());
        assert!(
            development.errors.iter().any(|e| e.contains("max_items")),
            "{:?}",
            development.errors
        );
        // Errors name files relative to the app root: a deployer has no checkout.
        let root = dir.path().to_str().unwrap();
        assert!(
            development.errors.iter().all(|e| !e.contains(root)),
            "{:?}",
            development.errors
        );

        let production = target("production", "");
        assert!(production.errors.is_empty(), "{:?}", production.errors);
        assert_eq!(checkout(production), json!({"max_items": 5}));
        // A config without files is given its code defaults, and is listed.
        let names: Vec<&str> = production.values.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, ["flags", "checkout"]);
        let flags: Value = serde_json::from_slice(&production.values[0].value).unwrap();
        assert_eq!(flags, json!({}));

        let named = target("development", "prod-eu");
        assert!(named.errors.is_empty(), "{:?}", named.errors);
        assert_eq!(checkout(named), json!({"max_items": 7}));
    }

    #[test]
    fn a_declared_config_is_given_to_who_its_scope_says() {
        use metapb::config::{GlobalScope, Scope, SharedScope};
        let dir = tempfile::tempdir().unwrap();
        let mut meta = meta(dir.path()).data;
        let resources = meta.resources.as_mut().unwrap();
        for name in ["billing", "users"] {
            resources.services.insert(
                name.into(),
                metapb::Service {
                    name: name.into(),
                    ..Default::default()
                },
            );
        }
        // billing and orders read flags; users reads nothing.
        for name in ["billing", "orders"] {
            resources
                .services
                .get_mut(name)
                .unwrap()
                .def
                .get_or_insert_with(Default::default)
                .resource_usage = Some(metapb::ResourceUsage {
                configs: vec![metapb::ConfigUsage {
                    config: "flags".into(),
                    ..Default::default()
                }],
                ..Default::default()
            });
        }
        for (key, scope) in [
            ("limits", Scope::Global(GlobalScope {})),
            ("unread", Scope::Shared(SharedScope {})),
        ] {
            resources.configs.insert(
                key.into(),
                metapb::Config {
                    name: key.into(),
                    scope: Some(scope),
                    ..Default::default()
                },
            );
        }
        let given: Vec<(String, Vec<String>)> = declared(&meta)
            .into_iter()
            .map(|c| (c.rid, c.services))
            .collect();
        assert_eq!(
            given,
            [
                (
                    "config:flags".to_string(),
                    vec!["billing".to_string(), "orders".to_string()]
                ),
                ("config:limits".to_string(), vec!["*".to_string()]),
                ("config:unread".to_string(), vec![]),
                (
                    "config:orders.checkout".to_string(),
                    vec!["orders".to_string()]
                ),
            ]
        );
    }

    #[test]
    fn a_deployer_gets_where_each_value_comes_from() {
        use buildpb::config_layer::Kind;
        let dir = tempfile::tempdir().unwrap();
        let meta = meta(dir.path());
        write(dir.path(), "orders/checkout.config.toml", "max_items = 3\n");
        write(
            dir.path(),
            "orders/checkout.production.config.toml",
            "# Production takes more.\nmax_items = 5\n",
        );
        // Wrong in prod-eu, which still says where.
        write(
            dir.path(),
            "orders/checkout.@prod-eu.config.toml",
            "max_items = 0\n",
        );
        // Never a deployed environment's.
        write(
            dir.path(),
            "orders/checkout.user.config.toml",
            "max_items = 9\n",
        );

        let configs = deployable(dir.path(), &meta).unwrap();
        let target = |env_type: &str, env_name: &str| {
            configs
                .targets
                .iter()
                .find(|t| t.env_type == env_type && t.env_name == env_name)
                .unwrap()
        };
        let files = |t: &buildpb::ConfigTarget| -> Vec<(String, Kind, String)> {
            t.sources[0]
                .layers
                .iter()
                .map(|l| (l.file.clone(), l.kind(), l.environment.clone()))
                .collect()
        };

        let production = target("production", "");
        // `flags` has no files, so no sources.
        assert_eq!(production.sources.len(), 1);
        let checkout = &production.sources[0];
        assert_eq!(
            (checkout.name.as_str(), checkout.service.as_deref()),
            ("checkout", Some("orders"))
        );
        assert_eq!(
            files(production),
            [
                (
                    "orders/checkout.config.toml".into(),
                    Kind::Base,
                    String::new()
                ),
                (
                    "orders/checkout.production.config.toml".into(),
                    Kind::EnvType,
                    "production".into()
                ),
            ]
        );
        let base: Value = serde_json::from_slice(&checkout.layers[0].value).unwrap();
        assert_eq!(base, json!({"max_items": 3}));
        // Set last by the production file, on its second line.
        assert_eq!(
            checkout.origins,
            [buildpb::ConfigOrigin {
                pointer: "/max_items".into(),
                layer: 1,
                line: 2,
                column: 1,
            }]
        );
        assert_eq!(checkout.layers[1].origins[0].line, 2);

        assert_eq!(files(target("development", "")).len(), 1);
        let eu = target("production", "prod-eu");
        assert!(!eu.errors.is_empty());
        assert!(eu.values.is_empty());
        // Each error with the file, place and config it is about.
        let errors: Vec<_> = eu.diagnostics.iter().filter(|d| !d.warning).collect();
        assert_eq!(errors.len(), eu.errors.len(), "{:?}", eu.diagnostics);
        assert_eq!(errors[0].file, "orders/checkout.@prod-eu.config.toml");
        assert_eq!(
            (errors[0].line, errors[0].config.as_str()),
            (1, "orders.checkout")
        );
        assert!(
            !errors[0].message.contains("prod-eu.config.toml"),
            "{}",
            errors[0].message
        );
        assert!(production.diagnostics.iter().all(|d| d.warning));
        assert_eq!(
            files(eu).last().unwrap(),
            &(
                "orders/checkout.@prod-eu.config.toml".to_string(),
                Kind::EnvName,
                "prod-eu".to_string()
            )
        );
    }

    #[test]
    fn what_a_file_writes_into_a_secret_field_is_redacted_in_its_sources() {
        let key = ConfigKey {
            service: None,
            name: "stripe".into(),
        };
        let decls = [Decl {
            key: key.clone(),
            schema: json!({
                "type": "object",
                "properties": {"api_key": {"x-encore-secret": "StripeKey"}, "region": {"type": "string"}},
            }),
        }];
        let root = Path::new("/app");
        let resolution = Resolution::new(
            vec![files::ResolvedConfig {
                key,
                value: json!({}),
                valid: false,
                layers: vec![files::LayerSource {
                    file: root.join("stripe.config.toml"),
                    overlay: files::Overlay::Base,
                    value: json!({"api_key": "sk_live_123", "region": "eu"}),
                    positions: Default::default(),
                }],
                origins: Default::default(),
            }],
            Vec::new(),
        );
        let sources = sources(&[root], &decls, &resolution);
        let value: Value = serde_json::from_slice(&sources[0].layers[0].value).unwrap();
        assert_eq!(value, json!({"api_key": "<redacted>", "region": "eu"}));
        assert_eq!(sources[0].layers[0].file, "stripe.config.toml");
    }

    #[test]
    fn an_app_without_configs_has_no_values_to_deploy() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(deployable(dir.path(), &AppProto::default()), None);
    }

    #[test]
    fn an_app_without_configs_writes_no_live_file() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("live.json");
        let configs = ConfigsForRun::with_live_path(live.clone());
        configs.refresh(&Arc::new(resolve(
            dir.path(),
            &AppProto::default(),
            &run_target(),
        )));
        assert!(!live.exists());
        assert!(configs.app_configs(&AppProto::default()).is_empty());
    }

    #[test]
    fn a_never_valid_config_starts_with_its_invalid_value() {
        let dir = tempfile::tempdir().unwrap();
        let meta = meta(dir.path());
        let configs = ConfigsForRun::with_live_path(dir.path().join("l.json"));
        write(dir.path(), "orders/checkout.config.toml", "max_items = 0\n");
        configs.refresh(&Arc::new(resolve(dir.path(), &meta, &run_target())));
        let entries = configs.app_configs(&meta);
        let checkout = entries
            .iter()
            .find(|e| e.encore_name == "checkout")
            .unwrap();
        let value: Value = serde_json::from_slice(&checkout.value).unwrap();
        assert_eq!(value, json!({"max_items": 0}));
    }
}
