//! `encore deploy check` — preflight validation for deploying to an Encore
//! Platform environment, without compiling or running tests.
//!
//! Combines `encore build check` (automatically parameterized with the target
//! environment's type, name, and `--group-by-base-image`) with Encore Platform
//! checks:
//! - Authentication, app link, and target environment existence/state.
//! - `app_root_relpath` parity between the platform and this git checkout.
//! - Cloud secrets coverage for the target environment (and `local` secrets
//!   used by platform tests unless `--skip-tests` is passed).
//! - Uncommitted changes in the git working tree.

use std::collections::HashMap;
use std::path::Path;

use clap::Args;
use encore_appconfig::files::EnvType;
use encore_lib::manifest::AppManifest;
use encore_lib::paths::find_app_root;
use encore_platform::PlatformError;
use encore_platform::app::{self as cloud_app, App};
use encore_platform::env::{self as cloud_env, Listed as CloudEnv};
use encore_platform::secrets::{
    self as cloud_secrets, EnvType as SecretEnvType, SecretKey, Selector,
};
use serde::Serialize;

use super::DeployError;
use super::new::Format;
use crate::daemon::build::GatewayUrls;
use crate::daemon::build::check::{
    self as build_check, CheckParams, ConfigTarget, Report, render_report,
};
use crate::session::Session;

/// The arguments `encore deploy check` takes.
#[derive(Debug, Clone, Args)]
pub struct Check {
    /// App to check (defaults to the app in the current directory)
    #[arg(long, value_name = "SLUG")]
    pub app: Option<String>,

    /// Existing environment name(s) or ID(s) to check (repeatable or
    /// comma-separated)
    ///
    /// Accepts environment names or IDs as shown in the Platform Dashboard.
    /// When neither `--env` nor `--env-type` is given, checks all non-deleted
    /// persistent environments plus readiness for a new preview environment.
    #[arg(short, long = "env", value_name = "NAME", value_delimiter = ',')]
    pub envs: Vec<String>,

    /// Hypothetical environment type(s) to check readiness for: development,
    /// preview, or production (repeatable or comma-separated)
    ///
    /// Checks configs and `--type <TYPE>` cloud secrets as if deploying to a
    /// new environment of each type, without inspecting existing environments.
    #[arg(long = "env-type", value_name = "TYPE", value_delimiter = ',')]
    pub env_types: Vec<String>,

    /// Skip checking `local` secrets required by platform tests during a deploy
    #[arg(long)]
    pub skip_tests: bool,

    /// Print the report as JSON
    #[arg(long, conflicts_with = "format")]
    pub json: bool,

    /// Output format
    #[arg(short, long, value_enum)]
    pub format: Option<Format>,
}

impl Check {
    /// Whether the caller requested JSON output via `--json` or `--format json`.
    pub fn wants_json(&self) -> bool {
        self.json || self.format == Some(Format::Json)
    }
}

/// Platform operations needed by `encore deploy check`, abstracted for tests.
trait Platform {
    fn app(&self, app: &str) -> Result<Option<App>, PlatformError>;
    fn env(&self, app: &str, env: &str) -> Result<CloudEnv, PlatformError>;
    fn list_envs(&self, app: &str) -> Result<Vec<CloudEnv>, PlatformError>;
    fn envs(&self, app: &str) -> Result<Vec<String>, PlatformError>;
    fn secrets(&self, app: &str) -> Result<Vec<SecretKey>, PlatformError>;
}

impl Platform for Session {
    fn app(&self, app: &str) -> Result<Option<App>, PlatformError> {
        self.runtime
            .block_on(cloud_app::get(&self.client, &self.token, app))
    }

    fn env(&self, app: &str, env: &str) -> Result<CloudEnv, PlatformError> {
        self.runtime
            .block_on(cloud_env::listed(&self.client, &self.token, app, env))
    }

    fn list_envs(&self, app: &str) -> Result<Vec<CloudEnv>, PlatformError> {
        self.runtime
            .block_on(cloud_env::list(&self.client, &self.token, app))
    }

    fn envs(&self, app: &str) -> Result<Vec<String>, PlatformError> {
        self.runtime
            .block_on(cloud_env::names(&self.client, &self.token, app))
    }

    fn secrets(&self, app: &str) -> Result<Vec<SecretKey>, PlatformError> {
        self.runtime
            .block_on(cloud_secrets::list(&self.client, &self.token, app, &[]))
    }
}

/// Which environment(s) were checked by [`evaluate`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum CheckedTargets {
    Single {
        env: String,
        env_type: Option<String>,
    },
    All {
        envs: Vec<String>,
    },
}

impl CheckedTargets {
    fn subject(&self) -> String {
        match self {
            CheckedTargets::Single { env, .. } => format!("deploy check ({env})"),
            CheckedTargets::All { envs } if envs.is_empty() => "deploy check".to_string(),
            CheckedTargets::All { envs } => format!("deploy check ({})", envs.join(", ")),
        }
    }
}

/// JSON output envelope for `encore deploy check --json`.
#[derive(Debug, Serialize)]
struct JsonOutput {
    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    env_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    envs: Option<Vec<String>>,
    #[serde(flatten)]
    report: Report,
}

/// Runs `encore deploy check` and returns the exit code (`0` on pass, `1` on
/// check failures).
pub fn run(args: Check) -> anyhow::Result<i32> {
    let cwd = std::env::current_dir()?;
    match execute(&cwd, &args) {
        Ok(code) => Ok(code),
        Err(err) => crate::report::fail(&err),
    }
}

/// Runs `encore deploy check` for an explicit `app_root` (used by the MCP
/// `deploy_check` tool) and returns the plain-text grouped report.
pub(crate) fn run_for_mcp(app_root: &Path, args: &Check) -> Result<String, DeployError> {
    let manifest = AppManifest::load(app_root)?;
    let local_app_id = Some(manifest.app_id.trim().to_owned()).filter(|id| !id.is_empty());
    let app_slug = match &args.app {
        Some(app) => app.clone(),
        None => local_app_id.clone().ok_or(DeployError::NotLinked)?,
    };
    let cloud = Session::connect::<DeployError>()?;
    let (targets, report) = evaluate(
        app_root,
        local_app_id.as_deref(),
        &app_slug,
        args,
        &cloud,
        false,
    )?;
    Ok(render_report(&report, &targets.subject(), false))
}

fn execute(cwd: &Path, args: &Check) -> Result<i32, DeployError> {
    let (app_root, _) = find_app_root(cwd)?;
    let manifest = AppManifest::load(&app_root)?;
    let local_app_id = Some(manifest.app_id.trim().to_owned()).filter(|id| !id.is_empty());

    let app_slug = match &args.app {
        Some(app) => app.clone(),
        None => local_app_id.clone().ok_or(DeployError::NotLinked)?,
    };

    let cloud = Session::connect::<DeployError>()?;
    let wants_json = args.wants_json();
    let color = !wants_json && crate::term::colors_enabled_stdout();

    let (targets, report) = evaluate(
        &app_root,
        local_app_id.as_deref(),
        &app_slug,
        args,
        &cloud,
        color,
    )?;

    if wants_json {
        let output = match targets {
            CheckedTargets::Single { env, env_type } => JsonOutput {
                env: Some(env),
                env_type,
                envs: None,
                report: report.clone(),
            },
            CheckedTargets::All { envs } => JsonOutput {
                env: None,
                env_type: None,
                envs: Some(envs),
                report: report.clone(),
            },
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&output).expect("report serializes")
        );
    } else {
        let subject = targets.subject();
        print!("{}", render_report(&report, &subject, color));
    }

    Ok(if report.valid { 0 } else { 1 })
}

/// Evaluates all local build checks and Encore Platform checks for deploying
/// `app_root` to `app_slug`, scoped by `args.envs` and `args.env_types`.
fn evaluate(
    app_root: &Path,
    local_app_id: Option<&str>,
    app_slug: &str,
    args: &Check,
    platform: &dyn Platform,
    color: bool,
) -> Result<(CheckedTargets, Report), DeployError> {
    // 1. Validate `--env-type` filters.
    let mut report = Report::new();
    let mut requested_types = Vec::new();
    let mut had_invalid_type = false;
    for raw in &args.env_types {
        match parse_deploy_env_type(raw) {
            Ok(t) => {
                if !requested_types.contains(&t) {
                    requested_types.push(t);
                }
            }
            Err(err) => {
                had_invalid_type = true;
                report.error("config", err, None, None);
            }
        }
    }

    let mut requested_envs = Vec::new();
    for raw in &args.envs {
        let name = raw.trim();
        if !name.is_empty() && !requested_envs.iter().any(|n| n == name) {
            requested_envs.push(name.to_string());
        }
    }

    // 2. Fetch app & target environment(s) from Encore Platform.
    let app = platform
        .app(app_slug)?
        .ok_or_else(|| DeployError::NoSuchApp {
            app: app_slug.to_owned(),
        })?;

    let (target_envs, hypothetical_types, targets, build_params) =
        if had_invalid_type && requested_types.is_empty() && requested_envs.is_empty() {
            let params = CheckParams {
                app_root: app_root.to_path_buf(),
                env_types: Vec::new(),
                env_names: Vec::new(),
                config_targets: Some(Vec::new()),
                services: None,
                platform: Some("linux/amd64".to_string()),
                build_config: None,
                infra_config: None,
                group_by_base_image: true,
                build_env: None,
                gateway_urls: GatewayUrls::default(),
                color,
            };
            (
                Vec::new(),
                Vec::new(),
                CheckedTargets::All { envs: Vec::new() },
                params,
            )
        } else if requested_envs.len() == 1 && requested_types.is_empty() {
            let requested_env = &requested_envs[0];
            let env = match platform.env(app_slug, requested_env) {
                Ok(env) => env,
                Err(err) if is_not_found(&err) => {
                    return Err(DeployError::NoSuchEnv {
                        app: app_slug.to_owned(),
                        env: requested_env.clone(),
                        found: platform.envs(app_slug).unwrap_or_default(),
                    });
                }
                Err(err) => return Err(DeployError::Platform(err)),
            };

            // Check target environment state.
            match env.state.as_str() {
                "deleted" => report.error(
                    "platform",
                    format!("environment {:?} has been deleted", env.name),
                    None,
                    None,
                ),
                "paused" => report.warn(
                    "platform",
                    format!("environment {:?} is currently paused", env.name),
                    None,
                    None,
                ),
                _ => {}
            }

            let (config_env_type, _) = map_platform_env_kind(&env.kind);
            let params = CheckParams {
                app_root: app_root.to_path_buf(),
                env_types: config_env_type
                    .map(|t| vec![t.as_str().to_string()])
                    .unwrap_or_default(),
                env_names: vec![env.name.clone()],
                config_targets: None,
                services: None,
                platform: Some("linux/amd64".to_string()),
                build_config: None,
                infra_config: None,
                group_by_base_image: true,
                build_env: None,
                gateway_urls: GatewayUrls {
                    template: None,
                    overrides: env.gateway_urls.clone(),
                },
                color,
            };
            let summary = CheckedTargets::Single {
                env: env.name.clone(),
                env_type: config_env_type.map(|t| t.as_str().to_string()),
            };
            (vec![env], Vec::new(), summary, params)
        } else {
            let default_mode = requested_envs.is_empty() && requested_types.is_empty();

            // Resolve any existing environments to check:
            // - explicit `--env` names/IDs, or
            // - in default mode (neither `--env` nor `--env-type`), all non-deleted
            //   persistent environments.
            let existing_envs: Vec<CloudEnv> = if !requested_envs.is_empty() {
                let listed = platform.list_envs(app_slug)?;
                let listed_names: Vec<String> = listed.iter().map(|e| e.name.clone()).collect();
                let mut selected: Vec<CloudEnv> = Vec::new();
                for req in &requested_envs {
                    let env = match listed
                        .iter()
                        .find(|e| e.name == *req || (!e.id.is_empty() && e.id == *req))
                    {
                        Some(found) => found.clone(),
                        None => match platform.env(app_slug, req) {
                            Ok(env) => env,
                            Err(err) if is_not_found(&err) => {
                                return Err(DeployError::NoSuchEnv {
                                    app: app_slug.to_owned(),
                                    env: req.clone(),
                                    found: listed_names,
                                });
                            }
                            Err(err) => return Err(DeployError::Platform(err)),
                        },
                    };
                    if !selected
                        .iter()
                        .any(|e| e.name == env.name && e.id == env.id)
                    {
                        selected.push(env);
                    }
                }
                selected
            } else if default_mode {
                platform
                    .list_envs(app_slug)?
                    .into_iter()
                    .filter(|e| e.state != "deleted" && is_persistent_env(&e.kind))
                    .collect()
            } else {
                // `--env-type` alone checks hypothetical environments of those
                // types without querying existing environments.
                Vec::new()
            };

            // Hypothetical environment types to check:
            // - explicit `--env-type` values, or
            // - in default mode, a new `preview` environment.
            let hypothetical_types = if default_mode {
                vec![EnvType::Preview]
            } else {
                requested_types
            };

            let mut config_targets =
                Vec::with_capacity(existing_envs.len() + hypothetical_types.len());
            let mut env_labels = Vec::with_capacity(existing_envs.len() + hypothetical_types.len());

            for env in &existing_envs {
                match env.state.as_str() {
                    "deleted" => report.error(
                        "platform",
                        format!("environment {:?} has been deleted", env.name),
                        None,
                        None,
                    ),
                    "paused" => report.warn(
                        "platform",
                        format!("environment {:?} is currently paused", env.name),
                        None,
                        None,
                    ),
                    _ => {}
                }
                let gw_urls = GatewayUrls {
                    template: None,
                    overrides: env.gateway_urls.clone(),
                };
                if let Err(err) = gw_urls.check() {
                    report.error(
                        "frontend",
                        format!("environment {:?}: {err}", env.name),
                        None,
                        None,
                    );
                }
                match map_platform_env_kind(&env.kind).0 {
                    Some(et) => config_targets.push(ConfigTarget {
                        label: env.name.clone(),
                        env_type: et,
                        env_name: env.name.clone(),
                    }),
                    None => report.error(
                        "platform",
                        format!(
                            "environment {:?} has unknown type {:?}; cannot validate app config",
                            env.name, env.kind
                        ),
                        None,
                        None,
                    ),
                }
                env_labels.push(env.name.clone());
            }

            for &et in &hypothetical_types {
                let label = et.as_str().to_string();
                config_targets.push(ConfigTarget {
                    label: label.clone(),
                    env_type: et,
                    env_name: String::new(),
                });
                if !env_labels.iter().any(|name| name == &label) {
                    env_labels.push(label);
                }
            }

            let params = CheckParams {
                app_root: app_root.to_path_buf(),
                env_types: Vec::new(),
                env_names: Vec::new(),
                config_targets: Some(config_targets),
                services: None,
                platform: Some("linux/amd64".to_string()),
                build_config: None,
                infra_config: None,
                group_by_base_image: true,
                build_env: None,
                gateway_urls: GatewayUrls::default(),
                color,
            };
            let summary = CheckedTargets::All { envs: env_labels };
            (existing_envs, hypothetical_types, summary, params)
        };

    // 2. Run local `encore build check` once, parameterized for all target env(s).
    let build_outcome = build_check::evaluate(&build_params);
    report.extend(build_outcome.report);

    // 3. Verify `app_root_relpath` matches this git checkout (only when checking
    //    the app this checkout is linked to).
    let same_checkout = local_app_id == Some(app_slug);
    let repo_root = crate::git::repo_root(app_root).ok().flatten();
    if same_checkout && let Some(repo) = repo_root.as_deref() {
        check_app_root_relpath(app_root, repo, &app.app_root_relpath, &mut report);
    }

    // 4. Verify cloud secrets coverage for the target environment(s) (and
    //    `local` for platform tests unless `--skip-tests`).
    let cloud_secrets = platform.secrets(app_slug)?;
    check_secrets_coverage(
        &build_outcome.parsed,
        &cloud_secrets,
        &target_envs,
        &hypothetical_types,
        args.skip_tests,
        &mut report,
    );

    // 5. Check git working tree for uncommitted changes.
    if same_checkout && let Some(repo) = repo_root.as_deref() {
        check_git_dirty(repo, &mut report);
    }

    report.sort();
    Ok((targets, report))
}

fn is_not_found(err: &PlatformError) -> bool {
    err.http_status() == Some(404)
        || matches!(err.code(), Some("not_found" | "env_not_found"))
        || (err.code() == Some("validation") && err.invalid_field() == Some("env"))
}

/// Parses a `--env-type` filter value for `encore deploy check`.
fn parse_deploy_env_type(raw: &str) -> Result<EnvType, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "development" | "dev" | "persistent" => Ok(EnvType::Development),
        "preview" | "pr" | "ephemeral" => Ok(EnvType::Preview),
        "production" | "prod" => Ok(EnvType::Production),
        other => Err(format!(
            "unknown deploy environment type {other:?} (expected development, preview, or production)"
        )),
    }
}

/// Whether `kind` represents a persistent environment (`production` or
/// `persistent`/`development`), as opposed to an ephemeral PR preview.
fn is_persistent_env(kind: &str) -> bool {
    matches!(
        kind.trim().to_ascii_lowercase().as_str(),
        "production" | "persistent" | "development"
    )
}

/// Maps the platform's environment `type` (`production`, `persistent`,
/// `ephemeral`) to `(config env-type, secret env-type)`.
fn map_platform_env_kind(kind: &str) -> (Option<EnvType>, Option<SecretEnvType>) {
    match kind.trim().to_ascii_lowercase().as_str() {
        "production" => (Some(EnvType::Production), Some(SecretEnvType::Production)),
        "persistent" | "development" => {
            (Some(EnvType::Development), Some(SecretEnvType::Development))
        }
        "ephemeral" | "preview" => (Some(EnvType::Preview), Some(SecretEnvType::Preview)),
        _ => (None, None),
    }
}

/// Verifies that `app_root`'s relative path inside `repo_root` matches
/// `app.app_root_relpath` on Encore Platform.
fn check_app_root_relpath(
    app_root: &Path,
    repo_root: &Path,
    platform_relpath: &str,
    report: &mut Report,
) {
    let canon_app =
        encore_lib::paths::canonicalize(app_root).unwrap_or_else(|_| app_root.to_path_buf());
    let canon_repo =
        encore_lib::paths::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let Ok(actual_rel) = canon_app.strip_prefix(&canon_repo) else {
        return;
    };
    let actual = normalize_relpath(&actual_rel.to_string_lossy());
    let expected = normalize_relpath(platform_relpath);
    if actual != expected {
        report.error(
            "platform",
            format!(
                "Encore Platform expects encore.app.json at {expected:?}, but this repository has it at {actual:?}"
            ),
            None,
            Some("update the app root directory in Encore Cloud settings or run `encore platform link`".to_string()),
        );
    }
}

fn normalize_relpath(raw: &str) -> String {
    let cleaned = raw
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_matches('/')
        .to_string();
    if cleaned.is_empty() || cleaned == "." {
        ".".to_string()
    } else {
        cleaned
    }
}

/// Maps a deploy [`EnvType`] to its [`SecretEnvType`].
fn secret_env_type(env_type: EnvType) -> Option<SecretEnvType> {
    match env_type {
        EnvType::Production => Some(SecretEnvType::Production),
        EnvType::Development => Some(SecretEnvType::Development),
        EnvType::Preview => Some(SecretEnvType::Preview),
        EnvType::Local | EnvType::Test => None,
    }
}

/// Checks whether every secret required by the app has a live value on Encore
/// Platform covering each existing target environment and each hypothetical
/// environment type (plus `local` for platform tests unless `skip_tests` is
/// set).
fn check_secrets_coverage(
    parsed: &build_check::ParsedSummary,
    cloud: &[SecretKey],
    target_envs: &[CloudEnv],
    hypothetical_types: &[EnvType],
    skip_tests: bool,
    report: &mut Report,
) {
    if !parsed.parse_complete {
        report.warn(
            "secrets",
            "the app has parse errors, so some declared secrets may not be checked",
            None,
            None,
        );
    }

    let by_key: HashMap<&str, &SecretKey> = cloud.iter().map(|s| (s.key.as_str(), s)).collect();

    for (secret, requirement) in &parsed.required_secrets {
        let key = secret.cloud_key();
        let found = by_key.get(key.as_str()).copied();

        for env in target_envs {
            let (_, env_type) = map_platform_env_kind(&env.kind);
            if !requirement.required_in_env(&env.name, env_type) {
                continue;
            }
            let covered_for_env = found.is_some_and(|sk| covers_env(sk, env, env_type));
            if !covered_for_env {
                let hint = match env_type {
                    Some(t) => format!(
                        "run `encore secret set --env {} {key}` or `encore secret set --type {} {key}`",
                        env.name,
                        t.as_str()
                    ),
                    None => format!("run `encore secret set --env {} {key}`", env.name),
                };
                let env_desc = match env_type {
                    Some(t) => format!("{:?} ({})", env.name, t.as_str()),
                    None => format!("{:?}", env.name),
                };
                report.error(
                    "secrets",
                    format!(
                        "secret {key:?} has no value for environment {env_desc} on Encore Platform"
                    ),
                    None,
                    Some(hint),
                );
            }
        }

        let covered_names = found.map(SecretKey::specific_envs).unwrap_or_default();
        for &et in hypothetical_types {
            let Some(secret_type) = secret_env_type(et) else {
                continue;
            };
            let covered = found.is_some_and(|sk| sk.covers(secret_type));
            if !covered && requirement.may_match_type(secret_type, &covered_names) {
                report.error(
                    "secrets",
                    format!(
                        "secret {key:?} has no value for new {} environments on Encore Platform",
                        et.as_str()
                    ),
                    None,
                    Some(format!(
                        "run `encore secret set --type {} {key}`",
                        et.as_str()
                    )),
                );
            }
        }

        if !skip_tests && requirement.required_for_tests() {
            let covered_for_local = found.is_some_and(|sk| sk.covers(SecretEnvType::Local));
            if !covered_for_local {
                report.warn(
                    "secrets",
                    format!(
                        "secret {key:?} has no `local` value on Encore Platform; platform tests will run without it"
                    ),
                    None,
                    Some(format!(
                        "run `encore secret set --type local {key}` (or deploy with `--skip-tests`)"
                    )),
                );
            }
        }
    }
}

/// Whether `sk` has a live group covering `env` (either via its env type or
/// by targeting this specific environment by name or id).
fn covers_env(sk: &SecretKey, env: &CloudEnv, env_type: Option<SecretEnvType>) -> bool {
    if let Some(t) = env_type
        && sk.covers(t)
    {
        return true;
    }
    sk.groups.iter().filter(|g| g.is_live()).any(|group| {
        group.selector.iter().any(|selector| match selector {
            Selector::SpecificEnv { env: target } => {
                target.name == env.name || (!env.id.is_empty() && target.id == env.id)
            }
            Selector::EnvType { .. } => false,
        })
    })
}

/// Warns about uncommitted changes to tracked files that Encore Platform
/// won't see during a deploy.
fn check_git_dirty(repo_root: &Path, report: &mut Report) {
    let dirty = crate::git::run(
        repo_root,
        &["status", "--porcelain", "--untracked-files=no"],
    )
    .is_ok_and(|out| !out.is_empty());
    if dirty {
        report.warn(
            "git",
            "you have uncommitted changes — they will not be deployed until committed and pushed",
            None,
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::build::check::Severity;
    use encore_platform::ApiError;
    use encore_platform::secrets::{EnvRef, Group};
    use std::collections::BTreeMap;

    struct FakePlatform {
        app: Option<App>,
        env: std::cell::RefCell<Option<Result<CloudEnv, PlatformError>>>,
        listed_envs: Vec<CloudEnv>,
        env_names: Vec<String>,
        secrets: Vec<SecretKey>,
    }

    impl Platform for FakePlatform {
        fn app(&self, _app: &str) -> Result<Option<App>, PlatformError> {
            Ok(self.app.clone())
        }

        fn env(&self, _app: &str, _env: &str) -> Result<CloudEnv, PlatformError> {
            self.env.borrow_mut().take().expect("fake env called once")
        }

        fn list_envs(&self, _app: &str) -> Result<Vec<CloudEnv>, PlatformError> {
            Ok(self.listed_envs.clone())
        }

        fn envs(&self, _app: &str) -> Result<Vec<String>, PlatformError> {
            Ok(self.env_names.clone())
        }

        fn secrets(&self, _app: &str) -> Result<Vec<SecretKey>, PlatformError> {
            Ok(self.secrets.clone())
        }
    }

    fn make_secret(key: &str, selectors: Vec<Selector>) -> SecretKey {
        SecretKey {
            key: key.to_string(),
            groups: vec![Group {
                id: "grp_1".to_string(),
                etag: "etag_1".to_string(),
                archived_at: None,
                selector: selectors,
            }],
        }
    }

    fn make_go_app_with_secret(root: &Path, app_id: &str) {
        std::fs::write(
            root.join("encore.app.json"),
            format!(r#"{{"id": "{app_id}"}}"#),
        )
        .unwrap();
        std::fs::create_dir_all(root.join("billing")).unwrap();
        std::fs::write(
            root.join("billing/encore.service.json"),
            r#"{"name": "billing", "lang": "go"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("billing/go.mod"),
            "module example.com/billing\n\ngo 1.24\n",
        )
        .unwrap();
        std::fs::write(
            root.join("billing/secrets.go"),
            r#"package billing

import "sdk.encore.dev/v2/secrets"

var StripeKey = secrets.New[string]("StripeKey")
var SharedKey = secrets.New[string]("SharedKey", secrets.Config{Scope: secrets.Shared})
"#,
        )
        .unwrap();
    }

    fn prod_env() -> CloudEnv {
        CloudEnv {
            id: "env_prod".to_string(),
            name: "production".to_string(),
            kind: "production".to_string(),
            cloud: "gcp".to_string(),
            state: "ready".to_string(),
            route: "prod-shop.encr.app".to_string(),
            static_frontends: Vec::new(),
            gateway_urls: BTreeMap::new(),
        }
    }

    #[test]
    fn passes_when_secret_is_covered_for_target_env() {
        let dir = tempfile::tempdir().unwrap();
        make_go_app_with_secret(dir.path(), "shop-1234");

        let platform = FakePlatform {
            app: Some(App {
                slug: "shop-1234".to_string(),
                app_root_relpath: ".".to_string(),
                ..Default::default()
            }),
            env: std::cell::RefCell::new(Some(Ok(prod_env()))),
            listed_envs: vec![],
            env_names: vec!["production".to_string()],
            secrets: vec![
                make_secret(
                    "billing.StripeKey",
                    vec![
                        Selector::EnvType {
                            kind: "production".to_string(),
                        },
                        Selector::EnvType {
                            kind: "local".to_string(),
                        },
                    ],
                ),
                make_secret(
                    "SharedKey",
                    vec![
                        Selector::EnvType {
                            kind: "production".to_string(),
                        },
                        Selector::EnvType {
                            kind: "local".to_string(),
                        },
                    ],
                ),
            ],
        };

        let args = Check {
            app: None,
            envs: vec!["production".to_string()],
            env_types: Vec::new(),
            skip_tests: false,
            json: false,
            format: None,
        };
        let (targets, report) = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &args,
            &platform,
            false,
        )
        .unwrap();
        assert_eq!(
            targets,
            CheckedTargets::Single {
                env: "production".to_string(),
                env_type: Some("production".to_string()),
            }
        );
        assert!(report.valid, "findings: {:?}", report.findings);
        assert_eq!(report.warnings, 0, "findings: {:?}", report.findings);

        // JSON envelope must omit `app`.
        let json = serde_json::to_value(JsonOutput {
            env: Some("production".to_string()),
            env_type: Some("production".to_string()),
            envs: None,
            report,
        })
        .unwrap();
        assert!(json.get("app").is_none(), "unexpected `app` key: {json}");
        assert_eq!(json["env"], "production");
        assert_eq!(json["env_type"], "production");
    }

    #[test]
    fn optional_secrets_are_checked_only_where_required() {
        let dir = tempfile::tempdir().unwrap();
        make_go_app_with_secret(dir.path(), "shop-1234");
        std::fs::write(
            dir.path().join("billing/secrets.go"),
            r#"package billing

import "sdk.encore.dev/v2/secrets"

var Analytics = secrets.NewOptional[string]("Analytics")
var Webhook = secrets.NewOptional[string]("Webhook", secrets.OptionalConfig{Scope: secrets.Shared})
var Payments = secrets.NewOptional[string]("Payments", secrets.OptionalConfig{RequiredIn: "production ~ name(canary)"})
var LocalOnly = secrets.NewOptional[string]("LocalOnly", secrets.OptionalConfig{RequiredIn: "local"})
var TestsOnly = secrets.NewOptional[string]("TestsOnly", secrets.OptionalConfig{RequiredIn: "test"})
"#,
        )
        .unwrap();
        let outcome = build_check::evaluate(&CheckParams::from_args(
            dir.path().to_path_buf(),
            &Default::default(),
            false,
        ));
        assert!(outcome.report.valid, "{:?}", outcome.report.findings);
        let canary = CloudEnv {
            name: "canary".into(),
            ..prod_env()
        };

        let mut report = Report::new();
        check_secrets_coverage(
            &outcome.parsed,
            &[],
            &[canary],
            &[EnvType::Preview],
            true,
            &mut report,
        );
        assert!(report.findings.is_empty(), "{:?}", report.findings);

        check_secrets_coverage(
            &outcome.parsed,
            &[],
            &[prod_env()],
            &[EnvType::Production, EnvType::Development],
            false,
            &mut report,
        );
        assert_eq!(
            (report.errors, report.warnings),
            (2, 2),
            "{:?}",
            report.findings
        );
        let has = |secret: &str, target: &str| {
            report
                .findings
                .iter()
                .any(|f| f.message.contains(secret) && f.message.contains(target))
        };
        assert!(has("billing.Payments", "environment \"production\""));
        assert!(has("billing.Payments", "new production"));
        assert!(has("billing.LocalOnly", "`local`"));
        assert!(has("billing.TestsOnly", "`local`"));
    }

    #[test]
    fn dotenv_still_needs_a_value_for_an_optional_secret() {
        let dir = tempfile::tempdir().unwrap();
        make_go_app_with_secret(dir.path(), "shop-1234");
        std::fs::write(
            dir.path().join("billing/secrets.go"),
            r#"package billing
import "sdk.encore.dev/v2/secrets"
var Token = secrets.NewOptional[string]("Token")
var Unused = secrets.NewOptional[string]("Unused")
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "TOKEN=${secret:Token}\nOVERRIDE=${secret:Unused}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("billing/.env"), "OVERRIDE=public\n").unwrap();
        let outcome = build_check::evaluate(&CheckParams::from_args(
            dir.path().to_path_buf(),
            &Default::default(),
            false,
        ));
        assert!(outcome.report.valid, "{:?}", outcome.report.findings);
        let mut report = Report::new();
        check_secrets_coverage(&outcome.parsed, &[], &[prod_env()], &[], true, &mut report);
        assert_eq!(report.errors, 1, "{:?}", report.findings);
        assert!(report.findings[0].message.contains("billing.Token"));
    }

    #[test]
    fn errors_when_target_env_secret_is_missing_and_warns_on_missing_local_secret() {
        let dir = tempfile::tempdir().unwrap();
        make_go_app_with_secret(dir.path(), "shop-1234");

        let platform = FakePlatform {
            app: Some(App {
                slug: "shop-1234".to_string(),
                app_root_relpath: ".".to_string(),
                ..Default::default()
            }),
            env: std::cell::RefCell::new(Some(Ok(prod_env()))),
            listed_envs: vec![],
            env_names: vec!["production".to_string()],
            secrets: vec![],
        };

        let args = Check {
            app: None,
            envs: vec!["production".to_string()],
            env_types: Vec::new(),
            skip_tests: false,
            json: false,
            format: None,
        };
        let (_, report) = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &args,
            &platform,
            false,
        )
        .unwrap();
        assert!(!report.valid);
        assert!(
            report.findings.iter().any(|f| {
                f.severity == Severity::Error
                    && f.category == "secrets"
                    && f.message.contains("billing.StripeKey")
                    && f.message.contains("production")
            }),
            "findings: {:?}",
            report.findings
        );
        assert!(
            report.findings.iter().any(|f| {
                f.severity == Severity::Error
                    && f.category == "secrets"
                    && f.message.contains("SharedKey")
                    && f.message.contains("production")
            }),
            "findings: {:?}",
            report.findings
        );
        assert!(
            report.findings.iter().any(|f| {
                f.severity == Severity::Warning
                    && f.category == "secrets"
                    && f.message.contains("`local`")
            }),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn specific_env_secret_selector_satisfies_env_and_skip_tests_suppresses_local_warning() {
        let dir = tempfile::tempdir().unwrap();
        make_go_app_with_secret(dir.path(), "shop-1234");

        let platform = FakePlatform {
            app: Some(App {
                slug: "shop-1234".to_string(),
                app_root_relpath: ".".to_string(),
                ..Default::default()
            }),
            env: std::cell::RefCell::new(Some(Ok(prod_env()))),
            listed_envs: vec![],
            env_names: vec!["production".to_string()],
            secrets: vec![
                make_secret(
                    "billing.StripeKey",
                    vec![Selector::SpecificEnv {
                        env: EnvRef {
                            id: "env_prod".to_string(),
                            name: "production".to_string(),
                        },
                    }],
                ),
                make_secret(
                    "SharedKey",
                    vec![Selector::SpecificEnv {
                        env: EnvRef {
                            id: "env_prod".to_string(),
                            name: "production".to_string(),
                        },
                    }],
                ),
            ],
        };

        let args = Check {
            app: None,
            envs: vec!["production".to_string()],
            env_types: Vec::new(),
            skip_tests: true,
            json: false,
            format: None,
        };
        let (_, report) = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &args,
            &platform,
            false,
        )
        .unwrap();
        assert!(report.valid, "findings: {:?}", report.findings);
        assert_eq!(report.warnings, 0, "findings: {:?}", report.findings);
    }

    #[test]
    fn checks_all_non_deleted_persistent_envs_plus_new_preview_when_env_omitted() {
        let dir = tempfile::tempdir().unwrap();
        make_go_app_with_secret(dir.path(), "shop-1234");

        let staging_env = CloudEnv {
            id: "env_stg".to_string(),
            name: "staging".to_string(),
            kind: "persistent".to_string(),
            cloud: "gcp".to_string(),
            state: "paused".to_string(),
            route: String::new(),
            static_frontends: Vec::new(),
            gateway_urls: BTreeMap::new(),
        };
        let deleted_env = CloudEnv {
            id: "env_old".to_string(),
            name: "old-staging".to_string(),
            kind: "persistent".to_string(),
            cloud: "gcp".to_string(),
            state: "deleted".to_string(),
            route: String::new(),
            static_frontends: Vec::new(),
            gateway_urls: BTreeMap::new(),
        };
        let existing_preview_env = CloudEnv {
            id: "env_pr42".to_string(),
            name: "pr-42".to_string(),
            kind: "ephemeral".to_string(),
            cloud: "encore".to_string(),
            state: "paused".to_string(),
            route: String::new(),
            static_frontends: Vec::new(),
            gateway_urls: BTreeMap::new(),
        };

        let platform = FakePlatform {
            app: Some(App {
                slug: "shop-1234".to_string(),
                app_root_relpath: ".".to_string(),
                ..Default::default()
            }),
            env: std::cell::RefCell::new(None),
            listed_envs: vec![prod_env(), staging_env, deleted_env, existing_preview_env],
            env_names: vec![],
            // Cover production, development, and local — but NOT preview, and
            // attach a specific-env selector for `pr-42` to confirm the
            // synthetic preview check requires `--type preview` (not an
            // existing preview env selector).
            secrets: vec![
                make_secret(
                    "billing.StripeKey",
                    vec![
                        Selector::EnvType {
                            kind: "production".to_string(),
                        },
                        Selector::EnvType {
                            kind: "development".to_string(),
                        },
                        Selector::EnvType {
                            kind: "local".to_string(),
                        },
                        Selector::SpecificEnv {
                            env: EnvRef {
                                id: "env_pr42".to_string(),
                                name: "pr-42".to_string(),
                            },
                        },
                    ],
                ),
                make_secret(
                    "SharedKey",
                    vec![
                        Selector::EnvType {
                            kind: "production".to_string(),
                        },
                        Selector::EnvType {
                            kind: "development".to_string(),
                        },
                        Selector::EnvType {
                            kind: "preview".to_string(),
                        },
                        Selector::EnvType {
                            kind: "local".to_string(),
                        },
                    ],
                ),
            ],
        };

        let args = Check {
            app: None,
            envs: Vec::new(),
            env_types: Vec::new(),
            skip_tests: false,
            json: false,
            format: None,
        };
        let (targets, report) = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &args,
            &platform,
            false,
        )
        .unwrap();

        assert_eq!(
            targets,
            CheckedTargets::All {
                envs: vec![
                    "production".to_string(),
                    "staging".to_string(),
                    "preview".to_string(),
                ],
            }
        );
        // Should warn about paused `staging`, NOT deleted `old-staging` or ephemeral `pr-42`.
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.severity == Severity::Warning && f.message.contains("\"staging\"")),
            "findings: {:?}",
            report.findings
        );
        assert!(
            !report
                .findings
                .iter()
                .any(|f| f.message.contains("old-staging") || f.message.contains("pr-42")),
            "deleted or existing preview env should not be checked: {:?}",
            report.findings
        );
        // `billing.StripeKey` is missing a `--type preview` value for new preview envs.
        assert!(!report.valid);
        assert_eq!(report.errors, 1, "findings: {:?}", report.findings);
        assert!(
            report.findings.iter().any(|f| {
                f.severity == Severity::Error
                    && f.category == "secrets"
                    && f.message.contains("billing.StripeKey")
                    && f.message.contains("new preview environments")
            }),
            "findings: {:?}",
            report.findings
        );
    }

    #[test]
    fn reports_no_such_env_with_suggestions() {
        let dir = tempfile::tempdir().unwrap();
        make_go_app_with_secret(dir.path(), "shop-1234");

        let platform = FakePlatform {
            app: Some(App {
                slug: "shop-1234".to_string(),
                app_root_relpath: ".".to_string(),
                ..Default::default()
            }),
            env: std::cell::RefCell::new(Some(Err(PlatformError::Api(ApiError {
                status: 404,
                code: "not_found".to_string(),
                detailed_error: String::new(),
                detail: None,
            })))),
            listed_envs: vec![],
            env_names: vec!["staging".to_string(), "production".to_string()],
            secrets: vec![],
        };

        let args = Check {
            app: None,
            envs: vec!["prod".to_string()],
            env_types: Vec::new(),
            skip_tests: false,
            json: false,
            format: None,
        };
        let err = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &args,
            &platform,
            false,
        )
        .unwrap_err();
        assert!(
            matches!(err, DeployError::NoSuchEnv { ref env, ref found, .. } if env == "prod" && found.len() == 2),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn detects_app_root_relpath_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        crate::git::run(repo, &["init"]).unwrap();
        let app_dir = repo.join("backend");
        std::fs::create_dir_all(&app_dir).unwrap();
        make_go_app_with_secret(&app_dir, "shop-1234");

        let mut report = Report::new();
        check_app_root_relpath(&app_dir, repo, ".", &mut report);
        assert!(!report.valid);
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.category == "platform" && f.message.contains("\"backend\"")),
            "findings: {:?}",
            report.findings
        );

        let mut ok_report = Report::new();
        check_app_root_relpath(&app_dir, repo, "backend", &mut ok_report);
        assert!(ok_report.valid);
    }

    #[test]
    fn warns_only_on_uncommitted_changes_without_requiring_any_remote() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        crate::git::run(repo, &["init", "-b", "feature"]).unwrap();
        crate::git::run(repo, &["config", "user.email", "test@example.com"]).unwrap();
        crate::git::run(repo, &["config", "user.name", "Test"]).unwrap();
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        crate::git::run(repo, &["add", "README.md"]).unwrap();
        crate::git::run(repo, &["commit", "-m", "initial"]).unwrap();

        let mut clean_report = Report::new();
        check_git_dirty(repo, &mut clean_report);
        assert!(clean_report.valid);
        assert_eq!(
            clean_report.warnings, 0,
            "findings: {:?}",
            clean_report.findings
        );

        std::fs::write(repo.join("README.md"), "modified\n").unwrap();
        let mut dirty_report = Report::new();
        check_git_dirty(repo, &mut dirty_report);
        assert!(dirty_report.valid);
        assert!(
            dirty_report.findings.iter().any(|f| {
                f.severity == Severity::Warning
                    && f.category == "git"
                    && f.message.contains("uncommitted changes")
            }),
            "findings: {:?}",
            dirty_report.findings
        );
    }

    #[test]
    fn filters_by_env_types_and_env_names() {
        let dir = tempfile::tempdir().unwrap();
        make_go_app_with_secret(dir.path(), "shop-1234");

        let staging_env = CloudEnv {
            id: "env_stg".to_string(),
            name: "staging".to_string(),
            kind: "persistent".to_string(),
            cloud: "gcp".to_string(),
            state: "ready".to_string(),
            route: String::new(),
            static_frontends: Vec::new(),
            gateway_urls: BTreeMap::new(),
        };
        let secrets = vec![
            make_secret(
                "billing.StripeKey",
                vec![
                    Selector::EnvType {
                        kind: "production".to_string(),
                    },
                    Selector::EnvType {
                        kind: "local".to_string(),
                    },
                ],
            ),
            make_secret(
                "SharedKey",
                vec![
                    Selector::EnvType {
                        kind: "production".to_string(),
                    },
                    Selector::EnvType {
                        kind: "development".to_string(),
                    },
                    Selector::EnvType {
                        kind: "preview".to_string(),
                    },
                    Selector::EnvType {
                        kind: "local".to_string(),
                    },
                ],
            ),
        ];

        let make_platform = || FakePlatform {
            app: Some(App {
                slug: "shop-1234".to_string(),
                app_root_relpath: ".".to_string(),
                ..Default::default()
            }),
            env: std::cell::RefCell::new(None),
            listed_envs: vec![prod_env(), staging_env.clone()],
            env_names: vec!["production".to_string(), "staging".to_string()],
            secrets: secrets.clone(),
        };

        // 1. `--env-type production` checks a hypothetical production env (even
        //    if no production env exists or an existing one is paused; requires
        //    `--type production` secret coverage, not a specific-env selector).
        let (targets, report) = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &Check {
                app: None,
                envs: Vec::new(),
                env_types: vec!["production".to_string()],
                skip_tests: false,
                json: false,
                format: None,
            },
            &FakePlatform {
                app: Some(App {
                    slug: "shop-1234".to_string(),
                    app_root_relpath: ".".to_string(),
                    ..Default::default()
                }),
                env: std::cell::RefCell::new(None),
                listed_envs: Vec::new(), // no existing envs needed
                env_names: Vec::new(),
                secrets: secrets.clone(),
            },
            false,
        )
        .unwrap();
        assert_eq!(
            targets,
            CheckedTargets::All {
                envs: vec!["production".to_string()],
            }
        );
        assert!(report.valid, "findings: {:?}", report.findings);

        // 2. `--env-type development,preview` checks hypothetical development and
        //    preview envs regardless of whether any exist on Encore Platform.
        let (targets, report) = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &Check {
                app: None,
                envs: Vec::new(),
                env_types: vec!["development".to_string(), "preview".to_string()],
                skip_tests: false,
                json: false,
                format: None,
            },
            &FakePlatform {
                app: Some(App {
                    slug: "shop-1234".to_string(),
                    app_root_relpath: ".".to_string(),
                    ..Default::default()
                }),
                env: std::cell::RefCell::new(None),
                listed_envs: Vec::new(),
                env_names: Vec::new(),
                secrets: secrets.clone(),
            },
            false,
        )
        .unwrap();
        assert_eq!(
            targets,
            CheckedTargets::All {
                envs: vec!["development".to_string(), "preview".to_string()],
            }
        );
        assert!(!report.valid);
        assert_eq!(report.errors, 2, "findings: {:?}", report.findings);
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.message.contains("new development environments")),
            "findings: {:?}",
            report.findings
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.message.contains("new preview environments")),
            "findings: {:?}",
            report.findings
        );

        // 3. `--env production,staging` checks both named existing envs (no synthetic preview).
        let (targets, report) = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &Check {
                app: None,
                envs: vec!["production".to_string(), "staging".to_string()],
                env_types: Vec::new(),
                skip_tests: false,
                json: false,
                format: None,
            },
            &make_platform(),
            false,
        )
        .unwrap();
        assert_eq!(
            targets,
            CheckedTargets::All {
                envs: vec!["production".to_string(), "staging".to_string()],
            }
        );
        assert!(!report.valid);
        assert_eq!(report.errors, 1, "findings: {:?}", report.findings);
        assert!(report.findings[0].message.contains("\"staging\""));

        // 4. `--env production --env-type preview` combines existing `production`
        //    with a hypothetical `preview` check.
        let (targets, report) = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &Check {
                app: None,
                envs: vec!["production".to_string()],
                env_types: vec!["preview".to_string()],
                skip_tests: false,
                json: false,
                format: None,
            },
            &make_platform(),
            false,
        )
        .unwrap();
        assert_eq!(
            targets,
            CheckedTargets::All {
                envs: vec!["production".to_string(), "preview".to_string()],
            }
        );
        assert!(!report.valid);
        assert_eq!(report.errors, 1, "findings: {:?}", report.findings);
        assert!(
            report.findings[0]
                .message
                .contains("new preview environments")
        );

        // 5. Multi-env check with an incomplete/unknown env `kind` fails instead of
        //    silently skipping config validation.
        let unknown_kind_env = CloudEnv {
            id: "env_custom".to_string(),
            name: "custom".to_string(),
            kind: String::new(),
            cloud: "gcp".to_string(),
            state: "ready".to_string(),
            route: String::new(),
            static_frontends: Vec::new(),
            gateway_urls: BTreeMap::new(),
        };
        let platform_with_unknown = FakePlatform {
            app: Some(App {
                slug: "shop-1234".to_string(),
                app_root_relpath: ".".to_string(),
                ..Default::default()
            }),
            env: std::cell::RefCell::new(None),
            listed_envs: vec![prod_env(), unknown_kind_env],
            env_names: vec!["production".to_string(), "custom".to_string()],
            secrets: secrets.clone(),
        };
        let (_, report) = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &Check {
                app: None,
                envs: vec!["production".to_string(), "custom".to_string()],
                env_types: Vec::new(),
                skip_tests: true,
                json: false,
                format: None,
            },
            &platform_with_unknown,
            false,
        )
        .unwrap();
        assert!(!report.valid);
        assert!(
            report.findings.iter().any(|f| {
                f.severity == Severity::Error
                    && f.category == "platform"
                    && f.message.contains("unknown type")
            }),
            "findings: {:?}",
            report.findings
        );
    }
}
