//! `Configs`: what each config the app declares resolves to in an
//! environment, its schema, and checking values (see
//! [`config`](crate::daemon::config) and [`encore_appconfig`]).
//!
//! The CLI's `encore config` and the MCP server's `config_*` tools are both
//! clients of these handlers: the MCP tools call the `configs_*` methods
//! below in-process.

use std::path::Path;

use connectrpc::{ConnectError, RequestContext, Response, ServiceRequest, ServiceResult};
use encore_appconfig::files::{
    self, Check, ConfigKey, Diagnostic, EnvType, Overlay, Resolution, Severity, Target,
};
use encore_daemon_api as v3;
use encore_lib::metapb;
use encore_parser::AppProto;
use serde_json::Value;

use super::{Api, status};
use crate::daemon::config::{key_of, service_dirs};

#[allow(refining_impl_trait)]
impl v3::Configs for Api {
    async fn list(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListConfigsRequest>,
    ) -> ServiceResult<v3::ListConfigsResponse> {
        Response::ok(self.configs_list(request.to_owned_message()).await?)
    }

    async fn get(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetConfigRequest>,
    ) -> ServiceResult<v3::GetConfigResponse> {
        Response::ok(self.configs_get(request.to_owned_message()).await?)
    }

    async fn schema(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetConfigSchemaRequest>,
    ) -> ServiceResult<v3::GetConfigSchemaResponse> {
        Response::ok(self.configs_schema(request.to_owned_message()).await?)
    }

    async fn validate(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ValidateConfigsRequest>,
    ) -> ServiceResult<v3::ValidateConfigsResponse> {
        Response::ok(self.configs_validate(request.to_owned_message()).await?)
    }

    async fn validate_value(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ValidateConfigValueRequest>,
    ) -> ServiceResult<v3::ValidateConfigValueResponse> {
        Response::ok(
            self.configs_validate_value(request.to_owned_message())
                .await?,
        )
    }

    async fn link(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::LinkConfigFilesRequest>,
    ) -> ServiceResult<v3::LinkConfigFilesResponse> {
        Response::ok(self.configs_link(request.to_owned_message()).await?)
    }

    async fn set(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::SetConfigValueRequest>,
    ) -> ServiceResult<v3::SetConfigValueResponse> {
        Response::ok(self.configs_set(request.to_owned_message()).await?)
    }
}

/// An app's metadata and where it is, for the handlers to read configs from.
struct App {
    root: std::path::PathBuf,
    meta: AppProto,
    /// The workspaces, whose parse of the checkout holds its config files.
    workspaces: std::sync::Arc<crate::daemon::workspace::Registry>,
    /// Where the daemon serves this checkout's config schemas
    /// (`<listener>/schemas/<app-ref>`, the reference naming the workspace),
    /// when it serves HTTP.
    schema_base: Option<String>,
}

impl App {
    fn services(&self) -> Vec<files::ServiceDir> {
        service_dirs(&self.meta)
    }

    /// Every config's value for `target`: as the checkout's parse resolves
    /// them, or else read from disk the same way.
    async fn resolve(&self, target: &Target) -> Resolution {
        let wanted = target.clone();
        let read = self
            .workspaces
            .read(&self.root, move |session| session.config_values(&wanted))
            .await;
        match read {
            Ok(resolution) => resolution,
            Err(_) => crate::daemon::config::resolve(&self.root, &self.meta, target),
        }
    }

    /// What is wrong with the config files in every environment: as the
    /// checkout's parse checks them, or else read from disk the same way.
    async fn check(&self) -> Check {
        match self.workspaces.read(&self.root, |s| s.config_check()).await {
            Ok(check) => check,
            Err(_) => crate::daemon::config::check(&self.root, &self.meta),
        }
    }

    /// Every file of every declared config, as it is on disk now: what is
    /// edited.
    fn files(&self) -> Vec<files::ConfigFile> {
        crate::daemon::config::config_files(&self.root, &self.meta)
    }

    /// Where the daemon serves the schema of `key`'s files.
    fn schema_url(&self, key: &ConfigKey) -> Option<String> {
        let base = self.schema_base.as_ref()?;
        Some(format!("{base}/{}.json", segment(&key.to_string())))
    }

    fn configs(&self) -> Vec<&metapb::Config> {
        let mut out: Vec<&metapb::Config> = self
            .meta
            .data
            .resources
            .as_ref()
            .map(|r| r.configs.values().collect())
            .unwrap_or_default();
        out.sort_by_key(|c| key_of(c));
        out
    }

    /// The config `config` names.
    fn find(
        &self,
        config: &buffa::MessageField<v3::ConfigRef>,
    ) -> Result<&metapb::Config, ConnectError> {
        let Some(config) = config.as_option() else {
            return Err(ConnectError::invalid_argument(
                "missing config name in request",
            ));
        };
        let (service, name) = match (config.service.as_str(), config.name.split_once('.')) {
            ("", Some((service, name))) => (Some(service), name),
            ("", None) => (None, config.name.as_str()),
            (service, _) => (Some(service), config.name.as_str()),
        };
        let configs = self.configs();
        let named: Vec<&metapb::Config> =
            configs.iter().copied().filter(|c| c.name == name).collect();
        let found = match service {
            Some(service) => named
                .iter()
                .copied()
                .find(|c| key_of(c).service.as_deref() == Some(service)),
            // An app-wide config of the name, or else the one service's own.
            None => match named.iter().copied().find(|c| key_of(c).service.is_none()) {
                Some(config) => Some(config),
                None => match named.as_slice() {
                    [one] => Some(*one),
                    [] => None,
                    several => {
                        let keys: Vec<String> =
                            several.iter().map(|c| format!("`{}`", key_of(c))).collect();
                        return Err(ConnectError::invalid_argument(format!(
                            "multiple services declare a config named `{name}`; specify one of: {}",
                            keys.join(", ")
                        )));
                    }
                },
            },
        };
        found.ok_or_else(|| {
            let wanted = match service {
                Some(service) => format!("{service}.{name}"),
                None => name.to_string(),
            };
            let declared: Vec<String> =
                configs.iter().map(|c| format!("`{}`", key_of(c))).collect();
            ConnectError::not_found(match declared.as_slice() {
                [] => format!("no config `{wanted}`: the app declares no configs"),
                _ => format!(
                    "no config `{wanted}`: the app declares {}",
                    declared.join(", ")
                ),
            })
        })
    }

    /// `paths`, relative to the app root, for a message.
    fn listed<'a>(&self, paths: impl IntoIterator<Item = &'a Path>) -> String {
        paths
            .into_iter()
            .map(|p| self.relative(p))
            .collect::<Vec<_>>()
            .join(" and ")
    }

    /// `path` as the API gives it: relative to the app root.
    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned()
    }

    fn diagnostic(&self, d: &Diagnostic, environments: Vec<String>) -> v3::ConfigDiagnostic {
        v3::ConfigDiagnostic {
            warning: d.severity == Severity::Warning,
            message: d.message.clone(),
            file: d
                .file
                .as_deref()
                .map(|f| self.relative(f))
                .unwrap_or_default(),
            line: d.position.map_or(0, |p| p.line),
            column: d.position.map_or(0, |p| p.column),
            config: d
                .config
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            environments,
            ..Default::default()
        }
    }

    /// The API's description of `config`.
    fn describe(&self, config: &metapb::Config) -> v3::Config {
        use metapb::config::Scope;
        let key = key_of(config);
        let scope = match &config.scope {
            Some(Scope::Local(_)) => v3::ConfigScope::CONFIG_SCOPE_SERVICE,
            Some(Scope::Shared(_)) => v3::ConfigScope::CONFIG_SCOPE_SHARED,
            Some(Scope::Global(_)) => v3::ConfigScope::CONFIG_SCOPE_GLOBAL,
            None => v3::ConfigScope::CONFIG_SCOPE_UNSPECIFIED,
        };
        let secret_scope = match &config.scope {
            Some(Scope::Local(_)) => "service",
            Some(Scope::Shared(_)) => "shared",
            Some(Scope::Global(_)) => "global",
            None => "",
        };
        let schema: Value = serde_json::from_str(&config.json_schema).unwrap_or(Value::Null);
        let secret_fields = encore_appconfig::secrets::secret_fields(&schema)
            .into_iter()
            .map(|field| v3::ConfigSecretField {
                pointer: field.path.iter().fold(String::new(), |at, (name, _)| {
                    encore_appconfig::pointer::push(&at, name)
                }),
                secret: field.name,
                // A secret field reads a secret of its config's own scope.
                scope: secret_scope.to_string(),
                ..Default::default()
            })
            .collect();
        let dir = match &key.service {
            None => String::new(),
            Some(svc) => self
                .services()
                .into_iter()
                .find(|s| &s.name == svc)
                .map(|s| self.relative(&self.root.join(&s.dir)))
                .unwrap_or_default(),
        };
        v3::Config {
            name: config.name.clone(),
            service: key.service.unwrap_or_default(),
            scope: scope.into(),
            // The declaration's doc comment, or else its type's.
            doc: config
                .def
                .as_ref()
                .and_then(|d| d.doc.clone())
                .filter(|d| !d.trim().is_empty())
                .or_else(|| {
                    schema
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default(),
            secret_fields,
            dir,
            schema_url: self.schema_url(&key_of(config)).unwrap_or_default(),
            ..Default::default()
        }
    }
}

/// The overlay a request's `layer` names: "base", "user", an environment
/// type, or "@<environment name>".
pub(crate) fn layer_of(layer: &str) -> Result<files::Overlay, String> {
    Ok(match layer {
        "base" => files::Overlay::Base,
        "user" => files::Overlay::User,
        "" => {
            return Err(
                "say which file: \"base\", \"user\", an environment type, or \"@<env-name>\""
                    .to_string(),
            );
        }
        layer => match layer.strip_prefix('@') {
            Some("") => return Err("`@` names no environment".to_string()),
            // The name goes into the file's: nothing that could leave the
            // config's directory.
            Some(name) if !is_env_name(name) => {
                return Err(format!(
                    "`{name}` is not an environment name: letters, digits, `-` and `_` only"
                ));
            }
            Some(name) => files::Overlay::EnvName(name.to_string()),
            None => match EnvType::parse(layer) {
                Some(t) => files::Overlay::EnvType(t.as_str().to_string()),
                None => {
                    return Err(format!(
                        "`{layer}` is not a layer: \"base\", \"user\", one of {}, or \"@<env-name>\"",
                        EnvType::ALL.map(EnvType::as_str).join(", ")
                    ));
                }
            },
        },
    })
}

/// Whether `name` can name an environment in a file name
/// (`<config>.@<name>.config.<ext>`): ASCII letters, digits, `-` and `_`.
fn is_env_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Writes `text` to the config file `file` of the app at `root`: only where
/// `file`'s directory is inside the app and what is at `file` is a regular
/// file, or nothing. Written as a sibling renamed over it, so a symlink put
/// there since is replaced rather than followed out of the app.
pub(crate) fn write_config_file(root: &Path, file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind, Write};

    let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else {
        return Err(Error::new(ErrorKind::InvalidInput, "not a file's path"));
    };
    if !encore_lib::paths::canonicalize(dir)?.starts_with(encore_lib::paths::canonicalize(root)?) {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "its directory is outside the app",
        ));
    }
    let permissions = match std::fs::symlink_metadata(file) {
        Ok(meta) if meta.file_type().is_file() => Some(meta.permissions()),
        Ok(_) => {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "it is not a regular file (a symlink?)",
            ));
        }
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };

    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!(
        ".{}.{}-{n}.tmp",
        name.to_string_lossy(),
        std::process::id()
    ));
    let written = (|| {
        // `create_new` makes the file, never opening one that is there.
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        out.write_all(text.as_bytes())?;
        if let Some(permissions) = permissions {
            out.set_permissions(permissions)?;
        }
        drop(out);
        std::fs::rename(&tmp, file)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// `text` as one segment of a URL's path: anything but the unreserved
/// characters percent-encoded.
fn segment(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The environment a request asks for, as the files' [`Target`], and as the
/// response echoes it.
fn target_of(
    environment: &buffa::MessageField<v3::ConfigEnvironment>,
) -> Result<(Target, v3::ConfigEnvironment), ConnectError> {
    let env = environment.as_option().cloned().unwrap_or_default();
    let env_type = match env.r#type.as_str() {
        "" => EnvType::Local,
        t => EnvType::parse(t).ok_or_else(|| {
            ConnectError::invalid_argument(format!(
                "`{t}` is not an environment type: one of {}",
                EnvType::ALL.map(EnvType::as_str).join(", ")
            ))
        })?,
    };
    let env_name = match (env.name.as_str(), env_type) {
        ("", EnvType::Local) => crate::daemon::config::run_target().env_name,
        ("", EnvType::Test) => crate::daemon::config::test_target().env_name,
        (name, _) => name.to_string(),
    };
    let user_override = env.user_overrides.unwrap_or(env_type == EnvType::Local);
    let echoed = v3::ConfigEnvironment {
        r#type: env_type.as_str().to_string(),
        name: env_name.clone(),
        user_overrides: Some(user_override),
        ..Default::default()
    };
    Ok((
        Target {
            env_type,
            env_name,
            user_override,
        },
        echoed,
    ))
}

impl Api {
    /// The app's metadata, as its checkout's parse has it.
    async fn config_app(
        &self,
        workspace: &buffa::MessageField<v3::WorkspaceRef>,
    ) -> Result<App, ConnectError> {
        let target = self.target(workspace)?;
        let meta = crate::daemon::app_meta(&self.daemon.workspaces, &target.app_root)
            .await
            .map_err(status)?;
        let schema_base = self
            .http
            .get()
            .map(|http| format!("{http}/schemas/{}", segment(&target.identity().app_ref())));
        Ok(App {
            root: target.app_root,
            meta,
            workspaces: self.daemon.workspaces.clone(),
            schema_base,
        })
    }

    pub(crate) async fn configs_set(
        &self,
        request: v3::SetConfigValueRequest,
    ) -> Result<v3::SetConfigValueResponse, ConnectError> {
        use encore_appconfig::files::{Format, SUFFIX, edit, link};

        let app = self.config_app(&request.workspace).await?;
        let config = app.find(&request.config)?;
        let key = key_of(config);
        let schema: Value = serde_json::from_str(&config.json_schema).map_err(|err| {
            ConnectError::failed_precondition(format!("the config's schema is not JSON: {err}"))
        })?;
        let overlay = layer_of(&request.layer).map_err(ConnectError::invalid_argument)?;
        let path = edit::path(&request.path).map_err(ConnectError::invalid_argument)?;
        let value: Option<Value> = if request.remove {
            None
        } else {
            Some(serde_json::from_str(&request.value_json).map_err(|err| {
                ConnectError::invalid_argument(format!("the value is not valid JSON: {err}"))
            })?)
        };

        // The layer's file, or the one to make.
        let files = app.files();
        let mine: Vec<&files::ConfigFile> = files.iter().filter(|f| f.key == key).collect();
        let existing: Vec<&&files::ConfigFile> =
            mine.iter().filter(|f| f.overlay == overlay).collect();
        let (file, format, text, created) = match existing.as_slice() {
            [file] => {
                let text = std::fs::read_to_string(&file.path).map_err(|err| {
                    ConnectError::failed_precondition(format!(
                        "read {}: {err}",
                        app.relative(&file.path)
                    ))
                })?;
                (file.path.clone(), file.format, text, false)
            }
            [] => {
                if value.is_none() {
                    return Ok(v3::SetConfigValueResponse {
                        file: String::new(),
                        diagnostics: self.config_problems(&app, &key).await,
                        ..Default::default()
                    });
                }
                // As the config's base file is written; TOML when it has none.
                let format = mine
                    .iter()
                    .find(|f| f.overlay == files::Overlay::Base)
                    .map_or(Format::Toml, |f| f.format);
                let ext = match format {
                    Format::Toml => "toml",
                    Format::Json => "json",
                };
                let qualifier = match &overlay {
                    files::Overlay::Base => String::new(),
                    files::Overlay::EnvType(t) => format!(".{t}"),
                    files::Overlay::EnvName(n) => format!(".@{n}"),
                    files::Overlay::User => ".user".to_string(),
                };
                let dir = match &key.service {
                    None => app.root.clone(),
                    Some(svc) => app
                        .services()
                        .into_iter()
                        .find(|s| &s.name == svc)
                        .map(|s| app.root.join(s.dir))
                        .ok_or_else(|| {
                            ConnectError::failed_precondition(format!(
                                "service {svc} has no directory"
                            ))
                        })?,
                };
                let path = dir.join(format!("{}{qualifier}{SUFFIX}.{ext}", key.name));
                // A file there, but not among the config's files: the ignore
                // rules leave it out, and a value written there would not be
                // read. (What is there but no file is refused when written.)
                if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
                    return Err(ConnectError::failed_precondition(format!(
                        "{} is ignored (by a .gitignore or .encoreignore), so its values are \
                         not read",
                        app.relative(&path)
                    )));
                }
                (path, format, edit::empty(format).to_string(), true)
            }
            several => {
                return Err(ConnectError::failed_precondition(format!(
                    "config `{key}` defines this layer in multiple files ({}); keep only one",
                    app.listed(several.iter().map(|f| f.path.as_path()))
                )));
            }
        };

        let mut edited = match &value {
            Some(value) => edit::set(format, &text, &path, value),
            None => edit::remove(format, &text, &path).map(|(text, _)| text),
        }
        .map_err(|err| ConnectError::invalid_argument(format!("{}: {err}", app.relative(&file))))?;
        // A new file names its schema, as `encore config link` would: after
        // the edit, which would otherwise put the value above the comment.
        if created
            && let Some(linked) = app
                .schema_url(&key)
                .and_then(|url| link::link(format, &edited, &url))
        {
            edited = linked;
        }

        // Checked as the file would read, before anything is written.
        let parsed = files::parse(format, &edited).map_err(|err| {
            ConnectError::internal(format!("the edited file does not parse: {}", err.message))
        })?;
        let errors =
            encore_appconfig::validate(&schema, &parsed.value, encore_appconfig::Mode::Layer);
        if !errors.is_empty() {
            let reasons: Vec<String> = errors.iter().map(ToString::to_string).collect();
            return Err(ConnectError::invalid_argument(format!(
                "invalid value for {}: {}",
                app.relative(&file),
                reasons.join("; ")
            )));
        }

        let changed = edited != text || created;
        if changed {
            write_config_file(&app.root, &file, &edited).map_err(|err| {
                ConnectError::failed_precondition(format!("write {}: {err}", app.relative(&file)))
            })?;
            // What is wrong with the files now, not before the watcher has
            // seen the edit.
            app.workspaces.wrote(&app.root, vec![file.clone()]).await;
        }
        Ok(v3::SetConfigValueResponse {
            file: app.relative(&file),
            created,
            changed,
            diagnostics: self.config_problems(&app, &key).await,
            ..Default::default()
        })
    }

    /// What is wrong with `key`'s files, in any environment.
    async fn config_problems(&self, app: &App, key: &ConfigKey) -> Vec<v3::ConfigDiagnostic> {
        app.check()
            .await
            .diagnostics
            .iter()
            .filter(|(d, _)| d.config.as_ref() == Some(key))
            .map(|(d, envs)| app.diagnostic(d, envs.clone()))
            .collect()
    }

    pub(crate) async fn configs_link(
        &self,
        request: v3::LinkConfigFilesRequest,
    ) -> Result<v3::LinkConfigFilesResponse, ConnectError> {
        let app = self.config_app(&request.workspace).await?;
        if app.schema_base.is_none() {
            return Err(ConnectError::failed_precondition(
                "the daemon is not serving HTTP, so schema URLs are unavailable",
            ));
        }
        let only: Vec<ConfigKey> = request
            .configs
            .iter()
            .map(|r| app.find(&buffa::MessageField::some(r.clone())).map(key_of))
            .collect::<Result<_, _>>()?;
        let mut files: Vec<v3::LinkedConfigFile> = Vec::new();
        for file in app.files() {
            if !only.is_empty() && !only.contains(&file.key) {
                continue;
            }
            // A file the resolver doesn't read names no schema: it is one of a
            // layer's two files.
            if let Some(files::Unread::LayerIn(other)) = &file.unread {
                let rel = app.relative(&file.path);
                if files.iter().any(|f| f.file == rel) {
                    continue;
                }
                files.push(v3::LinkedConfigFile {
                    file: rel,
                    config: file.key.to_string(),
                    not_linked: format!(
                        "{} has the same layer and is read instead; keep one",
                        app.relative(other)
                    ),
                    ..Default::default()
                });
                continue;
            }
            let url = app.schema_url(&file.key).expect("checked above");
            let text = std::fs::read_to_string(&file.path).map_err(|err| {
                ConnectError::failed_precondition(format!(
                    "read {}: {err}",
                    app.relative(&file.path)
                ))
            })?;
            let Some(linked) = files::link::link(file.format, &text, &url) else {
                files.push(v3::LinkedConfigFile {
                    file: app.relative(&file.path),
                    config: file.key.to_string(),
                    not_linked: "its root is not a JSON object".to_string(),
                    ..Default::default()
                });
                continue;
            };
            let changed = linked != text;
            if changed && !request.check {
                // Checked as `config set` writes: a file listed as a regular
                // one inside the app may have been swapped for a symlink since.
                write_config_file(&app.root, &file.path, &linked).map_err(|err| {
                    ConnectError::failed_precondition(format!(
                        "write {}: {err}",
                        app.relative(&file.path)
                    ))
                })?;
            }
            files.push(v3::LinkedConfigFile {
                file: app.relative(&file.path),
                config: file.key.to_string(),
                changed,
                ..Default::default()
            });
        }
        files.sort_by(|a, b| a.file.cmp(&b.file));
        Ok(v3::LinkConfigFilesResponse {
            files,
            ..Default::default()
        })
    }

    /// The schema an editor checks a config file against, as the daemon
    /// serves it over HTTP at `/schemas/<app-ref>/<config>.json` (or
    /// `<config>.value.json` for a whole value), for the workspace the
    /// reference names: `<app-id>#<workspace>`, or the id alone for the
    /// default one.
    pub(crate) async fn config_schema_for_editor(
        &self,
        app_ref: &str,
        file: &str,
    ) -> Result<Value, ConnectError> {
        let (name, whole) = match (file.strip_suffix(".value.json"), file.strip_suffix(".json")) {
            (Some(name), _) => (name, true),
            (None, Some(name)) => (name, false),
            (None, None) => {
                return Err(ConnectError::not_found(
                    "a config's schema is at <config>.json, or <config>.value.json",
                ));
            }
        };
        let workspace = buffa::MessageField::some(v3::WorkspaceRef {
            by: Some(v3::__buffa::oneof::workspace_ref::By::Ref(
                app_ref.to_string(),
            )),
            ..Default::default()
        });
        let app = self.config_app(&workspace).await?;
        let config = app.find(&buffa::MessageField::some(v3::ConfigRef {
            name: name.to_string(),
            ..Default::default()
        }))?;
        let schema: Value = serde_json::from_str(&config.json_schema).map_err(|err| {
            ConnectError::internal(format!("the config's schema is not JSON: {err}"))
        })?;
        let mut out = if whole {
            encore_appconfig::ide::for_value(&schema)
        } else {
            encore_appconfig::ide::for_file(&schema)
        };
        if let Value::Object(map) = &mut out {
            let key = key_of(config).to_string();
            map.insert("title".into(), Value::String(format!("config {key}")));
            if let Some(url) = app.schema_url(&key_of(config)) {
                let url = match (whole, url.strip_suffix(".json")) {
                    (true, Some(base)) => format!("{base}.value.json"),
                    _ => url,
                };
                map.insert("$id".into(), Value::String(url));
            }
        }
        Ok(out)
    }

    pub(crate) async fn configs_list(
        &self,
        request: v3::ListConfigsRequest,
    ) -> Result<v3::ListConfigsResponse, ConnectError> {
        let app = self.config_app(&request.workspace).await?;
        let resolution = app.resolve(&crate::daemon::config::run_target()).await;
        let configs = app
            .configs()
            .into_iter()
            .map(|config| {
                let resolved = resolution.get(&key_of(config));
                v3::ConfigSummary {
                    config: app.describe(config).into(),
                    valid: resolved.is_some_and(|r| r.valid),
                    files: resolved
                        .map(|r| r.sources().map(|f| app.relative(f)).collect())
                        .unwrap_or_default(),
                    ..Default::default()
                }
            })
            .collect();
        Ok(v3::ListConfigsResponse {
            configs,
            ..Default::default()
        })
    }

    pub(crate) async fn configs_get(
        &self,
        request: v3::GetConfigRequest,
    ) -> Result<v3::GetConfigResponse, ConnectError> {
        let app = self.config_app(&request.workspace).await?;
        let config = app.find(&request.config)?;
        let key = key_of(config);
        let (target, environment) = target_of(&request.environment)?;
        let resolution = app.resolve(&target).await;
        let Some(resolved) = resolution.get(&key) else {
            return Err(ConnectError::failed_precondition(format!(
                "config `{key}` has a schema that is not JSON; re-parse the app"
            )));
        };

        let schema: Value = serde_json::from_str(&config.json_schema).unwrap_or(Value::Null);
        let secrets = encore_appconfig::secrets::secret_fields(&schema);

        let layers: Vec<v3::ConfigLayer> = resolved
            .layers
            .iter()
            .enumerate()
            .map(|(i, layer)| {
                let (kind, environment) = match &layer.overlay {
                    Overlay::Base => (v3::ConfigLayerKind::CONFIG_LAYER_KIND_BASE, String::new()),
                    Overlay::EnvType(t) => {
                        (v3::ConfigLayerKind::CONFIG_LAYER_KIND_ENV_TYPE, t.clone())
                    }
                    Overlay::EnvName(n) => {
                        (v3::ConfigLayerKind::CONFIG_LAYER_KIND_ENV_NAME, n.clone())
                    }
                    Overlay::User => (v3::ConfigLayerKind::CONFIG_LAYER_KIND_USER, String::new()),
                };
                v3::ConfigLayer {
                    file: app.relative(&layer.file),
                    kind: kind.into(),
                    environment,
                    value_json: serde_json::to_string(&encore_appconfig::secrets::redacted(
                        &layer.value,
                        &secrets,
                    ))
                    .unwrap_or_default(),
                    origins: layer
                        .leaves()
                        .into_iter()
                        .map(|(pointer, position)| v3::ConfigValueOrigin {
                            pointer,
                            layer: i as u32,
                            line: position.map_or(0, |p| p.line),
                            column: position.map_or(0, |p| p.column),
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                }
            })
            .collect();
        let origins = resolved
            .origins
            .iter()
            .map(|(pointer, origin)| v3::ConfigValueOrigin {
                pointer: pointer.clone(),
                layer: origin.layer as u32,
                line: origin.position.map_or(0, |p| p.line),
                column: origin.position.map_or(0, |p| p.column),
                ..Default::default()
            })
            .collect();
        let diagnostics = resolution
            .diagnostics
            .iter()
            .filter(|d| d.config.as_ref().is_none_or(|c| *c == key))
            .map(|d| app.diagnostic(d, Vec::new()))
            .collect();

        Ok(v3::GetConfigResponse {
            config: app.describe(config).into(),
            environment: environment.into(),
            value_json: serde_json::to_string(&encore_appconfig::secrets::redacted(
                &resolved.value,
                &secrets,
            ))
            .unwrap_or_default(),
            valid: resolved.valid,
            layers,
            origins,
            defaulted: defaulted(&schema, &resolved.value),
            diagnostics,
            ..Default::default()
        })
    }

    pub(crate) async fn configs_schema(
        &self,
        request: v3::GetConfigSchemaRequest,
    ) -> Result<v3::GetConfigSchemaResponse, ConnectError> {
        let app = self.config_app(&request.workspace).await?;
        let config = app.find(&request.config)?;
        Ok(v3::GetConfigSchemaResponse {
            config: app.describe(config).into(),
            json_schema: config.json_schema.clone(),
            ..Default::default()
        })
    }

    pub(crate) async fn configs_validate(
        &self,
        request: v3::ValidateConfigsRequest,
    ) -> Result<v3::ValidateConfigsResponse, ConnectError> {
        let app = self.config_app(&request.workspace).await?;
        let only: Vec<ConfigKey> = request
            .configs
            .iter()
            .map(|r| app.find(&buffa::MessageField::some(r.clone())).map(key_of))
            .collect::<Result<_, _>>()?;
        let check = match request.environment.as_option() {
            None => app.check().await,
            Some(_) => {
                let (target, echoed) = target_of(&request.environment)?;
                let resolution = app.resolve(&target).await;
                let label = match echoed.name.as_str() {
                    "" => echoed.r#type.clone(),
                    name => format!("{}@{name}", echoed.r#type),
                };
                files::Check {
                    diagnostics: resolution
                        .diagnostics
                        .into_iter()
                        .map(|d| (d, vec![label.clone()]))
                        .collect(),
                    environments: vec![label],
                }
            }
        };
        let wanted =
            |d: &Diagnostic| only.is_empty() || d.config.as_ref().is_some_and(|c| only.contains(c));
        let diagnostics: Vec<v3::ConfigDiagnostic> = check
            .diagnostics
            .iter()
            .filter(|(d, _)| wanted(d))
            .map(|(d, envs)| app.diagnostic(d, envs.clone()))
            .collect();
        Ok(v3::ValidateConfigsResponse {
            valid: !diagnostics.iter().any(|d| !d.warning),
            checked: check.environments,
            diagnostics,
            ..Default::default()
        })
    }

    pub(crate) async fn configs_validate_value(
        &self,
        request: v3::ValidateConfigValueRequest,
    ) -> Result<v3::ValidateConfigValueResponse, ConnectError> {
        let app = self.config_app(&request.workspace).await?;
        let config = app.find(&request.config)?;
        let value: Value = serde_json::from_str(&request.value_json).map_err(|err| {
            ConnectError::invalid_argument(format!("the value is not valid JSON: {err}"))
        })?;
        let schema: Value = serde_json::from_str(&config.json_schema).map_err(|err| {
            ConnectError::failed_precondition(format!("the config's schema is not JSON: {err}"))
        })?;
        let mode = if request.layer {
            encore_appconfig::Mode::Layer
        } else {
            encore_appconfig::Mode::Full
        };
        let errors: Vec<v3::ConfigValueError> = encore_appconfig::validate(&schema, &value, mode)
            .into_iter()
            .map(|err| v3::ConfigValueError {
                pointer: err.pointer,
                message: err.message,
                ..Default::default()
            })
            .collect();
        Ok(v3::ValidateConfigValueResponse {
            valid: errors.is_empty(),
            errors,
            ..Default::default()
        })
    }
}

/// The top-level properties `value` leaves out that need no value: the ones
/// with a default in code. Secret fields, which config never sets, are not
/// among them.
fn defaulted(schema: &Value, value: &Value) -> Vec<String> {
    let root = match schema.get("$ref").and_then(Value::as_str) {
        Some(r) => r
            .strip_prefix('#')
            .and_then(|p| schema.pointer(p))
            .unwrap_or(schema),
        None => schema,
    };
    let Some(properties) = root.get("properties").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required: Vec<&str> = root
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    properties
        .iter()
        .filter(|(name, prop)| {
            !required.contains(&name.as_str())
                && value.get(name.as_str()).is_none()
                && prop.get(encore_appconfig::schema::SECRET_KEYWORD).is_none()
        })
        .map(|(name, _)| name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn defaulted_fields_are_the_optional_ones_left_out() {
        let schema = json!({
            "type": "object",
            "properties": {
                "max_items": {"type": "integer"},
                "currencies": {"type": "array"},
                "promo": {"type": "object"},
                "api_key": {"x-encore-secret": "K"},
            },
            "required": ["max_items"],
        });
        assert_eq!(
            defaulted(&schema, &json!({"max_items": 1, "promo": {}})),
            vec!["currencies"]
        );
    }

    #[test]
    fn a_config_file_is_written_only_as_a_regular_file_inside_the_app() {
        let tmp = tempfile::tempdir().unwrap();
        let (app, outside) = (tmp.path().join("app"), tmp.path().join("outside"));
        std::fs::create_dir_all(app.join("svc")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let file = app.join("svc/c.config.toml");
        write_config_file(&app, &file, "a = 1\n").unwrap();
        write_config_file(&app, &file, "a = 2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a = 2\n");
        // Nothing is left beside it.
        assert_eq!(std::fs::read_dir(app.join("svc")).unwrap().count(), 1);

        assert!(write_config_file(&app, &outside.join("c.config.toml"), "").is_err());
        assert!(write_config_file(&app, &app.join("svc/../../outside/c.config.toml"), "").is_err());

        #[cfg(unix)]
        {
            let target = outside.join("victim");
            std::fs::write(&target, "kept").unwrap();
            let link = app.join("svc/c.user.config.toml");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(write_config_file(&app, &link, "a = 3\n").is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
            // Nor through a directory that leads out.
            std::os::unix::fs::symlink(&outside, app.join("out")).unwrap();
            assert!(write_config_file(&app, &app.join("out/c.config.toml"), "").is_err());
            assert!(!outside.join("c.config.toml").exists());
        }
    }

    #[test]
    fn a_layer_names_an_environment_only_by_a_plain_name() {
        assert_eq!(
            layer_of("@prod-eu_2").unwrap(),
            Overlay::EnvName("prod-eu_2".into())
        );
        for layer in [
            "@../x", "@a/b", "@a\\b", "@..", "@.", "@a.b", "@a b", "@a\0",
        ] {
            assert!(layer_of(layer).is_err(), "{layer}");
        }
    }

    #[test]
    fn an_environment_defaults_to_what_encore_run_resolves() {
        let (target, echoed) = target_of(&buffa::MessageField::none()).unwrap();
        assert_eq!(target, crate::daemon::config::run_target());
        assert_eq!(echoed.user_overrides, Some(true));

        let (target, _) = target_of(&buffa::MessageField::some(v3::ConfigEnvironment {
            r#type: "production".into(),
            name: "prod-eu".into(),
            ..Default::default()
        }))
        .unwrap();
        assert_eq!(
            target,
            Target {
                env_type: EnvType::Production,
                env_name: "prod-eu".into(),
                user_override: false,
            }
        );
        assert!(
            target_of(&buffa::MessageField::some(v3::ConfigEnvironment {
                r#type: "prod".into(),
                ..Default::default()
            }))
            .is_err()
        );
    }
}
