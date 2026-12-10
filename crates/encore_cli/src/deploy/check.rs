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
//! - Git sync status (uncommitted changes and unpushed commits).

use std::collections::HashMap;
use std::path::Path;

use clap::Args;
use encore_lib::manifest::AppManifest;
use encore_lib::paths::find_app_root;
use encore_platform::PlatformError;
use encore_platform::app::{self as cloud_app, App, GitHubLink};
use encore_platform::env::{self as cloud_env, Listed as CloudEnv};
use encore_platform::secrets::{
    self as cloud_secrets, EnvType as SecretEnvType, SecretKey, Selector,
};
use serde::Serialize;

use super::DeployError;
use super::new::Format;
use crate::daemon::build::GatewayUrls;
use crate::daemon::build::check::{self as build_check, CheckParams, Report, render_report};
use crate::platform::remote::{self, NAME as ENCORE_REMOTE, ORIGIN};
use crate::session::Session;

/// The arguments `encore deploy check` takes.
#[derive(Debug, Clone, Args)]
pub struct Check {
    /// App to check (defaults to the app in the current directory)
    #[arg(long, value_name = "SLUG")]
    pub app: Option<String>,

    /// Environment to check deployment readiness for
    ///
    /// Accepts an environment name or ID as shown in the Platform Dashboard.
    #[arg(short, long, value_name = "NAME")]
    pub env: String,

    /// Skip checking `local` secrets required by platform tests during a deploy
    #[arg(long)]
    pub skip_tests: bool,

    /// Output format
    #[arg(short, long, value_enum, default_value_t = Format::Text)]
    pub format: Format,
}

/// Platform operations needed by `encore deploy check`, abstracted for tests.
trait Platform {
    fn app(&self, app: &str) -> Result<Option<App>, PlatformError>;
    fn env(&self, app: &str, env: &str) -> Result<CloudEnv, PlatformError>;
    fn envs(&self, app: &str) -> Result<Vec<String>, PlatformError>;
    fn secrets(&self, app: &str) -> Result<Vec<SecretKey>, PlatformError>;
    fn github_link(&self, app: &str) -> Result<GitHubLink, PlatformError>;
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

    fn envs(&self, app: &str) -> Result<Vec<String>, PlatformError> {
        self.runtime
            .block_on(cloud_env::names(&self.client, &self.token, app))
    }

    fn secrets(&self, app: &str) -> Result<Vec<SecretKey>, PlatformError> {
        self.runtime
            .block_on(cloud_secrets::list(&self.client, &self.token, app, &[]))
    }

    fn github_link(&self, app: &str) -> Result<GitHubLink, PlatformError> {
        self.runtime
            .block_on(cloud_app::github_link(&self.client, &self.token, app))
    }
}

/// JSON output envelope for `encore deploy check --format json`.
#[derive(Debug, Serialize)]
struct JsonOutput {
    app: String,
    env: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    env_type: Option<String>,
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

fn execute(cwd: &Path, args: &Check) -> Result<i32, DeployError> {
    let (app_root, _) = find_app_root(cwd)?;
    let manifest = AppManifest::load(&app_root)?;
    let local_app_id = Some(manifest.app_id.trim().to_owned()).filter(|id| !id.is_empty());

    let app_slug = match &args.app {
        Some(app) => app.clone(),
        None => local_app_id.clone().ok_or(DeployError::NotLinked)?,
    };

    let cloud = Session::connect::<DeployError>()?;
    let color = args.format == Format::Text && crate::term::colors_enabled_stdout();

    let (env_name, env_type_label, report) = evaluate(
        &app_root,
        local_app_id.as_deref(),
        &app_slug,
        args,
        &cloud,
        color,
    )?;

    match args.format {
        Format::Json => {
            let output = JsonOutput {
                app: app_slug,
                env: env_name,
                env_type: env_type_label,
                report: report.clone(),
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&output).expect("report serializes")
            );
        }
        Format::Text => {
            let subject = format!("deploy check ({app_slug}/{env_name})");
            print!("{}", render_report(&report, &subject, color));
        }
    }

    Ok(if report.valid { 0 } else { 1 })
}

/// Evaluates all local build checks and Encore Platform checks for deploying
/// `app_root` to `app_slug` / `args.env`.
fn evaluate(
    app_root: &Path,
    local_app_id: Option<&str>,
    app_slug: &str,
    args: &Check,
    platform: &dyn Platform,
    color: bool,
) -> Result<(String, Option<String>, Report), DeployError> {
    // 1. Fetch app & target environment from Encore Platform.
    let app = platform
        .app(app_slug)?
        .ok_or_else(|| DeployError::NoSuchApp {
            app: app_slug.to_owned(),
        })?;

    let env = match platform.env(app_slug, &args.env) {
        Ok(env) => env,
        Err(err) if is_not_found(&err) => {
            return Err(DeployError::NoSuchEnv {
                app: app_slug.to_owned(),
                env: args.env.clone(),
                found: platform.envs(app_slug).unwrap_or_default(),
            });
        }
        Err(err) => return Err(DeployError::Platform(err)),
    };

    let mut report = Report::new();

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

    let (config_env_type, secret_env_type) = map_platform_env_kind(&env.kind);

    // 2. Run local `encore build check` parameterized for this target environment.
    let build_outcome = build_check::evaluate(&CheckParams {
        app_root: app_root.to_path_buf(),
        env_type: config_env_type.map(str::to_string),
        env_name: Some(env.name.clone()),
        services: None,
        platform: Some("linux/amd64".to_string()),
        build_config: None,
        group_by_base_image: true,
        build_env: None,
        gateway_urls: GatewayUrls {
            template: None,
            overrides: env.gateway_urls.clone(),
        },
        color,
    });
    report.extend(build_outcome.report);

    // 3. Verify `app_root_relpath` matches this git checkout (only when checking
    //    the app this checkout is linked to).
    let same_checkout = local_app_id == Some(app_slug);
    let repo_root = crate::git::repo_root(app_root).ok().flatten();
    if same_checkout && let Some(repo) = repo_root.as_deref() {
        check_app_root_relpath(app_root, repo, &app.app_root_relpath, &mut report);
    }

    // 4. Verify cloud secrets coverage for the target environment (and `local`
    //    for platform tests unless `--skip-tests`).
    let cloud_secrets = platform.secrets(app_slug)?;
    check_secrets_coverage(
        &build_outcome.parsed,
        &cloud_secrets,
        &env,
        secret_env_type,
        args.skip_tests,
        &mut report,
    );

    // 5. Check git working-tree & remote push state.
    if same_checkout && let Some(repo) = repo_root.as_deref() {
        check_git_sync(repo, app_slug, platform, &mut report);
    }

    Ok((env.name, config_env_type.map(str::to_string), report))
}

fn is_not_found(err: &PlatformError) -> bool {
    err.http_status() == Some(404)
        || matches!(err.code(), Some("not_found" | "env_not_found"))
        || (err.code() == Some("validation") && err.invalid_field() == Some("env"))
}

/// Maps the platform's environment `type` (`production`, `persistent`,
/// `ephemeral`) to `(config env-type, secret env-type)`.
fn map_platform_env_kind(kind: &str) -> (Option<&'static str>, Option<SecretEnvType>) {
    match kind.trim().to_ascii_lowercase().as_str() {
        "production" => (Some("production"), Some(SecretEnvType::Production)),
        "persistent" | "development" => (Some("development"), Some(SecretEnvType::Development)),
        "ephemeral" | "preview" => (Some("preview"), Some(SecretEnvType::Preview)),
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

/// Checks whether every secret required by the app has a live value on Encore
/// Platform covering `env`.
fn check_secrets_coverage(
    parsed: &build_check::ParsedSummary,
    cloud: &[SecretKey],
    env: &CloudEnv,
    env_type: Option<SecretEnvType>,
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

    for (service, name) in &parsed.required_secrets {
        let key = cloud_secrets::key(service.as_deref(), name);
        let found = by_key.get(key.as_str()).copied();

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

        if !skip_tests {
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

/// Warns about uncommitted changes or unpushed commits that Encore Platform
/// won't see during a deploy.
fn check_git_sync(repo_root: &Path, app_slug: &str, platform: &dyn Platform, report: &mut Report) {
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

    let Ok(branch) = crate::git::run(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"]) else {
        return;
    };
    if branch.is_empty() || branch == "HEAD" {
        return;
    }

    let Some((remote_name, dest_label)) = deploy_remote(repo_root, app_slug, platform) else {
        return;
    };
    let range = format!("{remote_name}/{branch}..{branch}");
    match crate::git::run(repo_root, &["rev-list", "--count", &range]) {
        Ok(count_str) => {
            if let Ok(ahead) = count_str.parse::<usize>()
                && ahead > 0
            {
                let noun = if ahead == 1 { "commit" } else { "commits" };
                report.warn(
                    "git",
                    format!(
                        "you have {ahead} unpushed {noun} on {branch} — they will not be deployed until pushed to {dest_label}"
                    ),
                    None,
                    None,
                );
            }
        }
        Err(_) => {
            report.warn(
                "git",
                format!(
                    "cannot verify whether branch {branch} is pushed to {dest_label} (no local remote-tracking ref {remote_name}/{branch})"
                ),
                None,
                Some(format!(
                    "run `git fetch {remote_name}` or push {branch} to {dest_label} before deploying"
                )),
            );
        }
    }
}

fn deploy_remote(
    repo_root: &Path,
    app_slug: &str,
    platform: &dyn Platform,
) -> Option<(&'static str, &'static str)> {
    let has_encore = matches!(
        remote::existing(repo_root),
        Ok(remote::Existing::Encore { ref app_id, .. }) if app_id == app_slug
    );
    let has_origin = crate::git::remotes(repo_root)
        .ok()
        .is_some_and(|rs| rs.iter().any(|(name, _)| name == ORIGIN));

    match platform.github_link(app_slug) {
        Ok(link) if link.linked && has_origin => Some((ORIGIN, "GitHub")),
        Ok(_) if has_encore => Some((ENCORE_REMOTE, "Encore Cloud")),
        Err(_) if has_encore => Some((ENCORE_REMOTE, "Encore Cloud")),
        Err(_) if has_origin => Some((ORIGIN, "GitHub")),
        _ => None,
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
        env_names: Vec<String>,
        secrets: Vec<SecretKey>,
        github: GitHubLink,
    }

    impl Platform for FakePlatform {
        fn app(&self, _app: &str) -> Result<Option<App>, PlatformError> {
            Ok(self.app.clone())
        }

        fn env(&self, _app: &str, _env: &str) -> Result<CloudEnv, PlatformError> {
            self.env.borrow_mut().take().expect("fake env called once")
        }

        fn envs(&self, _app: &str) -> Result<Vec<String>, PlatformError> {
            Ok(self.env_names.clone())
        }

        fn secrets(&self, _app: &str) -> Result<Vec<SecretKey>, PlatformError> {
            Ok(self.secrets.clone())
        }

        fn github_link(&self, _app: &str) -> Result<GitHubLink, PlatformError> {
            Ok(self.github.clone())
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
            github: GitHubLink::default(),
        };

        let args = Check {
            app: None,
            env: "production".to_string(),
            skip_tests: false,
            format: Format::Text,
        };
        let (env_name, env_type, report) = evaluate(
            dir.path(),
            Some("shop-1234"),
            "shop-1234",
            &args,
            &platform,
            false,
        )
        .unwrap();
        assert_eq!(env_name, "production");
        assert_eq!(env_type.as_deref(), Some("production"));
        assert!(report.valid, "findings: {:?}", report.findings);
        assert_eq!(report.warnings, 0, "findings: {:?}", report.findings);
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
            env_names: vec!["production".to_string()],
            secrets: vec![],
            github: GitHubLink::default(),
        };

        let args = Check {
            app: None,
            env: "production".to_string(),
            skip_tests: false,
            format: Format::Text,
        };
        let (_, _, report) = evaluate(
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
            github: GitHubLink::default(),
        };

        let args = Check {
            app: None,
            env: "production".to_string(),
            skip_tests: true,
            format: Format::Text,
        };
        let (_, _, report) = evaluate(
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
            env_names: vec!["staging".to_string(), "production".to_string()],
            secrets: vec![],
            github: GitHubLink::default(),
        };

        let args = Check {
            app: None,
            env: "prod".to_string(),
            skip_tests: false,
            format: Format::Text,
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
    fn warns_when_local_branch_has_no_remote_tracking_ref() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        crate::git::run(repo, &["init", "-b", "feature"]).unwrap();
        crate::git::run(repo, &["config", "user.email", "test@example.com"]).unwrap();
        crate::git::run(repo, &["config", "user.name", "Test"]).unwrap();
        crate::git::run(
            repo,
            &["remote", "add", "origin", "git@github.com:org/repo.git"],
        )
        .unwrap();
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        crate::git::run(repo, &["add", "README.md"]).unwrap();
        crate::git::run(repo, &["commit", "-m", "initial"]).unwrap();

        let platform = FakePlatform {
            app: None,
            env: std::cell::RefCell::new(None),
            env_names: vec![],
            secrets: vec![],
            github: GitHubLink {
                linked: true,
                owner: "org".to_string(),
                name: "repo".to_string(),
                ..Default::default()
            },
        };

        let mut report = Report::new();
        check_git_sync(repo, "shop-1234", &platform, &mut report);
        assert!(report.valid);
        assert!(
            report.findings.iter().any(|f| {
                f.severity == Severity::Warning
                    && f.category == "git"
                    && f.message.contains("feature")
                    && f.message
                        .contains("no local remote-tracking ref origin/feature")
            }),
            "findings: {:?}",
            report.findings
        );
    }
}
