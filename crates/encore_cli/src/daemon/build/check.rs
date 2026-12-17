//! `encore build check` — fast, offline preflight validation of everything a
//! build needs other than actually compiling or running tests.
//!
//! Runs directly in-process via [`encore_parser::ParseSession`] (no daemon,
//! no Docker, no dependency installation, no writes to disk) so it works
//! identically locally, in CI, and as the local half of `encore deploy check`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use clap::Args;
use console::Style;
use encore_appconfig::files::{self, EnvType, Environment, Severity as ConfigSeverity, Target};
use encore_docker_build::Platform;
use encore_lib::manifest::AppManifest;
use encore_lib::settings::ResolvedSettings;
use encore_lib::{metapb, svcset};
use encore_parser::ParseSession;
use encore_parser::ir::{BuildConfig, Resource, SecretScope, ServiceLang};
use encore_parser::render::DiagnosticRenderer;
use serde::Serialize;

use super::build_env_file::BuildEnvFile;
use super::frontends::{FrontendBuild, GatewayUrls};
use super::{ServiceBuild, default_platform, images, named_by, packaging, strategy};
use crate::daemon::config;
use crate::daemon::js_install;
use crate::daemon::parser;
use crate::daemon::python::PythonTool;
use crate::secret::{Declared, Key, Requirement};

/// CLI arguments for `encore build check`.
#[derive(Debug, Clone, Default, Args)]
pub struct CheckArgs {
    /// Environment type(s) to check config files for: local, test,
    /// development, preview, or production (repeatable or comma-separated)
    #[arg(long = "env-type", value_name = "TYPE", value_delimiter = ',')]
    pub env_types: Vec<String>,

    /// Environment name(s) whose `@<name>` config overlays apply (repeatable or
    /// comma-separated)
    #[arg(long = "env", value_name = "NAME", value_delimiter = ',')]
    pub envs: Vec<String>,

    /// Service-set expression selecting which services to check (defaults to all)
    #[arg(short, long)]
    pub services: Option<String>,

    /// Target platform (e.g. `linux/amd64`). Defaults to `linux/<host-arch>`.
    #[arg(long)]
    pub platform: Option<String>,

    /// Validate a self-hosted infra config without building or looking up
    /// environment values. Use {image} for multiple images.
    #[arg(long = "config", value_name = "FILE")]
    pub infra_config: Option<PathBuf>,

    /// Path to the image-groups config file. Defaults to `encore.build.toml`
    /// if present.
    #[arg(long)]
    pub build_config: Option<PathBuf>,

    /// Ignore `encore.build.toml` and group selected services that share a
    /// base image into a single image named after the base.
    #[arg(long, conflicts_with = "build_config")]
    pub group_by_base_image: bool,

    /// TOML file of extra build-time environment variables for services and
    /// static frontends, overriding `.env` files.
    #[arg(long, value_name = "FILE")]
    pub build_env: Option<PathBuf>,

    /// Every gateway's URL, with `{gateway}` for its name:
    /// `https://{gateway}.staging.example.com`.
    #[arg(
        long,
        value_name = "URL",
        env = "ENCORE_BUILD_GATEWAY_URL_TEMPLATE",
        hide_env_values = true
    )]
    pub gateway_url_template: Option<String>,

    /// One gateway's URL, over the template's, as `<gateway>=<url>`.
    /// Repeated, or comma-separated.
    #[arg(
        long = "gateway-url",
        value_name = "GATEWAY=URL",
        env = "ENCORE_BUILD_GATEWAY_URLS",
        hide_env_values = true,
        value_delimiter = ',',
        value_parser = parse_gateway_url
    )]
    pub gateway_urls: Vec<(String, String)>,

    /// Print the report as JSON
    #[arg(long)]
    pub json: bool,
}

fn parse_gateway_url(value: &str) -> Result<(String, String), String> {
    match value.split_once('=') {
        Some((gateway, url)) if !gateway.is_empty() && !url.is_empty() => {
            Ok((gateway.to_string(), url.to_string()))
        }
        _ => Err(format!("{value:?} is not <gateway>=<url>")),
    }
}

/// Logical area used to group findings in `encore build check` and
/// `encore deploy check` output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Area {
    Platform,
    Parsing,
    Architecture,
    Policies,
    Config,
    Secrets,
    Environment,
    Packaging,
    Dependencies,
    Migrations,
    Git,
    Other,
}

impl Area {
    /// Maps a fine-grained finding category to its display area.
    pub fn from_category(category: &str) -> Self {
        match category {
            "platform" => Self::Platform,
            "manifest" | "settings" | "parse" => Self::Parsing,
            "gateway" | "pubsub" | "frontend" => Self::Architecture,
            "policy" => Self::Policies,
            "config" => Self::Config,
            "secrets" => Self::Secrets,
            "env" => Self::Environment,
            "packaging" => Self::Packaging,
            "deps" => Self::Dependencies,
            "migration" => Self::Migrations,
            "git" => Self::Git,
            _ => Self::Other,
        }
    }

    /// Human-readable section heading for terminal output.
    pub fn title(self) -> &'static str {
        match self {
            Self::Platform => "Platform",
            Self::Parsing => "Parsing",
            Self::Architecture => "Architecture",
            Self::Policies => "Policies",
            Self::Config => "Config",
            Self::Secrets => "Secrets",
            Self::Environment => "Environment",
            Self::Packaging => "Packaging",
            Self::Dependencies => "Dependencies",
            Self::Migrations => "Migrations",
            Self::Git => "Git",
            Self::Other => "Other",
        }
    }
}

/// Severity of one check finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

/// One problem or warning reported by `encore build check` or `encore deploy check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub severity: Severity,
    pub area: Area,
    pub category: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Aggregated report produced by `encore build check` and `encore deploy check`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub valid: bool,
    pub errors: usize,
    pub warnings: usize,
    pub findings: Vec<Finding>,
    /// Validated file for each image, after expanding the path template.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub infra_configs: BTreeMap<String, String>,
    /// Image -> variable -> expected type. No defaults or secret values.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub infra_variables: BTreeMap<String, BTreeMap<String, &'static str>>,
    /// File defaults for variables that are optional at every use, by image.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub infra_defaults: BTreeMap<String, BTreeMap<String, String>>,
}

impl Report {
    pub fn new() -> Self {
        Self {
            valid: true,
            errors: 0,
            warnings: 0,
            findings: Vec::new(),
            infra_configs: BTreeMap::new(),
            infra_variables: BTreeMap::new(),
            infra_defaults: BTreeMap::new(),
        }
    }

    pub fn error(
        &mut self,
        category: impl Into<String>,
        message: impl Into<String>,
        detail: Option<String>,
        hint: Option<String>,
    ) {
        let category = category.into();
        let area = Area::from_category(&category);
        self.valid = false;
        self.errors += 1;
        self.findings.push(Finding {
            severity: Severity::Error,
            area,
            category,
            message: message.into(),
            detail,
            hint,
        });
    }

    pub fn warn(
        &mut self,
        category: impl Into<String>,
        message: impl Into<String>,
        detail: Option<String>,
        hint: Option<String>,
    ) {
        let category = category.into();
        let area = Area::from_category(&category);
        self.warnings += 1;
        self.findings.push(Finding {
            severity: Severity::Warning,
            area,
            category,
            message: message.into(),
            detail,
            hint,
        });
    }

    /// Appends every finding from `other` into `self`.
    pub fn extend(&mut self, other: Report) {
        self.infra_configs.extend(other.infra_configs);
        self.infra_variables.extend(other.infra_variables);
        self.infra_defaults.extend(other.infra_defaults);
        for finding in other.findings {
            match finding.severity {
                Severity::Error => {
                    self.valid = false;
                    self.errors += 1;
                }
                Severity::Warning => {
                    self.warnings += 1;
                }
            }
            self.findings.push(finding);
        }
    }

    /// Stably orders findings by area (areas with errors first, then
    /// warning-only areas, in logical area order) and errors before warnings
    /// within each area.
    pub fn sort(&mut self) {
        let areas_with_errors: BTreeSet<Area> = self
            .findings
            .iter()
            .filter(|f| f.severity == Severity::Error)
            .map(|f| f.area)
            .collect();
        self.findings.sort_by_key(|f| {
            (
                !areas_with_errors.contains(&f.area),
                f.area,
                f.severity == Severity::Warning,
            )
        });
    }
}

/// One explicit environment target to validate app configs against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigTarget {
    pub label: String,
    pub env_type: EnvType,
    pub env_name: String,
}

/// Input parameters for [`evaluate`].
#[derive(Debug, Clone)]
pub struct CheckParams {
    pub app_root: PathBuf,
    pub env_types: Vec<String>,
    pub env_names: Vec<String>,
    /// When `Some`, validates configs against exactly these targets (used by
    /// `encore deploy check` to validate resolved platform environments in one pass).
    pub config_targets: Option<Vec<ConfigTarget>>,
    pub services: Option<String>,
    pub platform: Option<String>,
    pub build_config: Option<PathBuf>,
    pub infra_config: Option<PathBuf>,
    pub group_by_base_image: bool,
    pub build_env: Option<PathBuf>,
    pub gateway_urls: GatewayUrls,
    pub color: bool,
}

impl CheckParams {
    pub fn from_args(app_root: PathBuf, args: &CheckArgs, color: bool) -> Self {
        let mut overrides = BTreeMap::new();
        for (gw, url) in &args.gateway_urls {
            overrides.insert(gw.clone(), url.clone());
        }
        Self {
            app_root,
            env_types: args.env_types.clone(),
            env_names: args.envs.clone(),
            config_targets: None,
            services: args.services.clone(),
            platform: args.platform.clone(),
            build_config: args.build_config.clone(),
            infra_config: args.infra_config.clone(),
            group_by_base_image: args.group_by_base_image,
            build_env: args.build_env.clone(),
            gateway_urls: GatewayUrls {
                template: args.gateway_url_template.clone(),
                overrides,
            },
            color,
        }
    }
}

/// What `encore deploy check` reuses from the local parse without parsing the
/// app a second time.
#[derive(Debug, Clone, Default)]
pub struct ParsedSummary {
    /// Whether the parse had zero errors (secrets list is complete).
    pub parse_complete: bool,
    /// Secrets declared in code or referenced by `.env` / app configs.
    pub(crate) required_secrets: BTreeMap<Key, Requirement>,
}

/// Output of [`evaluate`].
#[derive(Debug, Clone)]
pub struct CheckOutcome {
    pub report: Report,
    pub parsed: ParsedSummary,
}

/// Entrypoint for `encore build check`. Returns process exit code (`0` or `1`).
pub fn run_cli(args: CheckArgs) -> anyhow::Result<i32> {
    let app_root = crate::find_app_root()?;
    let color = !args.json && crate::term::colors_enabled_stdout();
    let params = CheckParams::from_args(app_root, &args, color);
    let outcome = evaluate(&params);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&outcome.report)?);
    } else {
        print!("{}", render_report(&outcome.report, "build check", color));
    }
    Ok(if outcome.report.valid { 0 } else { 1 })
}

/// Renders a [`Report`] for terminal output, grouped by area with errors shown
/// above warnings.
pub fn render_report(report: &Report, subject: &str, color: bool) -> String {
    let err_style = Style::new().red().bold().force_styling(color);
    let warn_style = Style::new().yellow().bold().force_styling(color);
    let ok_style = Style::new().green().bold().force_styling(color);
    let heading_style = Style::new().bold().force_styling(color);
    let dim = Style::new().dim().force_styling(color);

    let mut by_area: BTreeMap<Area, (Vec<&Finding>, Vec<&Finding>)> = BTreeMap::new();
    for finding in &report.findings {
        let entry = by_area.entry(finding.area).or_default();
        match finding.severity {
            Severity::Error => entry.0.push(finding),
            Severity::Warning => entry.1.push(finding),
        }
    }

    // Areas with errors first, then warning-only areas; preserve logical Area
    // order within each tier.
    let mut areas: Vec<(Area, Vec<&Finding>, Vec<&Finding>)> = by_area
        .into_iter()
        .map(|(area, (errs, warns))| (area, errs, warns))
        .collect();
    areas.sort_by_key(|(area, errs, _)| (errs.is_empty(), *area));

    let mut out = String::new();
    for (idx, (area, errs, warns)) in areas.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let counts = format_counts(errs.len(), warns.len());
        out.push_str(&format!(
            "{} {}\n",
            heading_style.apply_to(area.title()),
            dim.apply_to(format!("({counts})"))
        ));

        for finding in errs.iter().chain(warns.iter()) {
            let mark = match finding.severity {
                Severity::Error => err_style.apply_to("✗"),
                Severity::Warning => warn_style.apply_to("!"),
            };
            let mut msg_lines = finding.message.lines();
            if let Some(first) = msg_lines.next() {
                out.push_str(&format!("  {mark} {first}\n"));
                for cont in msg_lines {
                    if cont.is_empty() {
                        out.push('\n');
                    } else {
                        out.push_str(&format!("    {cont}\n"));
                    }
                }
            } else {
                out.push_str(&format!("  {mark}\n"));
            }

            if let Some(detail) = &finding.detail {
                let mut lines: Vec<&str> = detail.lines().collect();
                while lines.last().is_some_and(|l| l.trim().is_empty()) {
                    lines.pop();
                }
                for line in lines {
                    if line.is_empty() {
                        out.push('\n');
                    } else {
                        out.push_str(&format!("      {line}\n"));
                    }
                }
            }

            if let Some(hint) = &finding.hint {
                out.push_str(&format!("    {} {hint}\n", dim.apply_to("hint:")));
            }
        }
    }

    for (image, path) in &report.infra_configs {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!(
            "{} Validated infra config {path} for image {image:?}\n",
            ok_style.apply_to("✓")
        ));
        if let Some(variables) = report.infra_variables.get(image) {
            let defaults = report.infra_defaults.get(image);
            for line in super::infra_config::variable_lines(variables, |name| {
                defaults?.get(name).map(|value| format!("default: {value}"))
            }) {
                out.push_str(&line);
                out.push('\n');
            }
        }
    }
    if !areas.is_empty() || !report.infra_configs.is_empty() {
        out.push('\n');
    }
    if report.valid {
        let suffix = match report.warnings {
            0 => String::new(),
            n => format!(" ({})", plural(n, "warning", "warnings")),
        };
        out.push_str(&format!(
            "{} {subject} passed{suffix}\n",
            ok_style.apply_to("✓")
        ));
    } else {
        let summary = format_counts(report.errors, report.warnings);
        out.push_str(&format!(
            "{} {subject} failed: {summary}\n",
            err_style.apply_to("✗")
        ));
    }
    out
}

fn format_counts(errors: usize, warnings: usize) -> String {
    match (errors, warnings) {
        (0, w) => plural(w, "warning", "warnings"),
        (e, 0) => plural(e, "error", "errors"),
        (e, w) => format!(
            "{}, {}",
            plural(e, "error", "errors"),
            plural(w, "warning", "warnings")
        ),
    }
}

fn plural(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {plural}")
    }
}

/// Parses `--env-type` accepting canonical names and common short aliases.
pub fn parse_env_type(raw: &str) -> Result<EnvType, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "local" => Ok(EnvType::Local),
        "test" => Ok(EnvType::Test),
        "development" | "dev" | "persistent" => Ok(EnvType::Development),
        "preview" | "pr" | "ephemeral" => Ok(EnvType::Preview),
        "production" | "prod" => Ok(EnvType::Production),
        other => Err(format!(
            "unknown environment type {other:?} (expected local, test, development, preview, or production)"
        )),
    }
}

/// Runs all offline build checks against `params.app_root` without compiling
/// services or running tests.
pub fn evaluate(params: &CheckParams) -> CheckOutcome {
    let mut report = Report::new();
    let mut summary = ParsedSummary::default();

    let app_root = encore_lib::paths::canonicalize(&params.app_root)
        .unwrap_or_else(|_| params.app_root.clone());

    // 1. Validate flags and inputs that don't require parsing.
    let platform = params.platform.clone().unwrap_or_else(default_platform);
    if Platform::parse(&platform).is_none() {
        report.error(
            "packaging",
            format!("invalid --platform {platform:?} (expected os/arch, e.g. linux/amd64)"),
            None,
            None,
        );
    }

    if let Err(err) = params.gateway_urls.check() {
        report.error("frontend", err, None, None);
    }

    let mut env_types = Vec::new();
    let mut had_invalid_env_type = false;
    for raw in &params.env_types {
        match parse_env_type(raw) {
            Ok(t) => {
                if !env_types.contains(&t) {
                    env_types.push(t);
                }
            }
            Err(err) => {
                had_invalid_env_type = true;
                report.error("config", err, None, None);
            }
        }
    }
    let mut env_names = Vec::new();
    for raw in &params.env_names {
        let name = raw.trim();
        if !name.is_empty() && !env_names.iter().any(|n| n == name) {
            env_names.push(name.to_string());
        }
    }

    let build_env = match &params.build_env {
        Some(path) => match std::fs::read(path) {
            Ok(bytes) => match BuildEnvFile::parse(&bytes) {
                Ok(file) => {
                    for name in &file.left_out {
                        report.warn(
                            "env",
                            format!(
                                "ignoring {name:?} from `--build-env` because Encore sets it automatically"
                            ),
                            None,
                            None,
                        );
                    }
                    Some(file)
                }
                Err(err) => {
                    report.error(
                        "env",
                        format!("invalid `--build-env` file {}: {err}", path.display()),
                        None,
                        None,
                    );
                    None
                }
            },
            Err(err) => {
                report.error(
                    "env",
                    format!("cannot read `--build-env` file {}: {err}", path.display()),
                    None,
                    None,
                );
                None
            }
        },
        None => None,
    };

    if let Err(err) = AppManifest::load(&app_root) {
        report.error(
            "manifest",
            format!("invalid encore.app.json: {err}"),
            None,
            None,
        );
    }

    let settings = match ResolvedSettings::for_app(&app_root) {
        Ok(s) => Some(s),
        Err(err) => {
            report.error(
                "settings",
                format!("cannot load Encore settings: {err}"),
                None,
                None,
            );
            None
        }
    };

    let service_set_str = params.services.as_deref().unwrap_or("all()");
    let service_set = match &settings {
        Some(s) => match s.parse_service_set(service_set_str) {
            Ok(expr) => Some(expr),
            Err(err) => {
                report.error(
                    "packaging",
                    format!("invalid --services expression {service_set_str:?}: {err}"),
                    None,
                    None,
                );
                None
            }
        },
        None => None,
    };

    // 2. Parse the application (in-process, read-only).
    let session = ParseSession::seed(app_root.clone());
    let out = session.output();
    let files = session.diagnostic_files(&out);
    let rendered = parser::render(&out, files.clone(), &app_root, params.color);
    let meta = &rendered.meta.data;

    summary.parse_complete = rendered.error_count == 0;
    if rendered.error_count > 0 {
        // Render diagnostics without quoting `.env` / `.env.local` source lines
        // so malformed entries containing secrets never leak into CLI/JSON logs.
        let mut detail =
            render_parse_diagnostics(&out.diagnostics, &files, &app_root, params.color).join("\n");
        if let Some(footer) = &rendered.footer {
            detail.push_str(footer);
        }
        report.error(
            "parse",
            format!(
                "{} found while parsing the app",
                plural(rendered.error_count, "parse error", "parse errors")
            ),
            (!detail.is_empty()).then_some(detail),
            None,
        );
    }
    for warning in &out.warnings {
        report.warn("parse", warning.clone(), None, None);
    }

    let mut derived = encore_parser::routes::from_meta(meta, rendered.meta.repo.type_set.as_ref());
    if !derived.unread.is_empty() {
        report.error(
            "parse",
            format!(
                "cannot read API specs for routing: {}",
                derived.unread.join("; ")
            ),
            None,
            None,
        );
    }

    // Collect required secrets (code declarations + .env ${secret:...} + config secret fields).
    let secret_decls = session.secret_declarations();
    summary.required_secrets = collect_required_secrets(meta, &secret_decls.declarations);

    // 3. Static need-graph invariants (mirroring platform/server/core/infra/need/model_v2.go).
    check_need_invariants(
        meta,
        &out.metadata.frontends,
        &secret_decls.declarations,
        &mut report,
    );

    // 4. Policies (same engine as `encore policy check`), stripping dotenv
    //    file contents so policy snippets never quote `.env` values.
    let policy_files: Vec<encore_parser::FileInput> = files
        .into_iter()
        .map(|mut f| {
            if f.role == encore_parser::FileRole::DotEnv {
                f.text.clear();
            }
            f
        })
        .collect();
    check_policies(
        &out.policy,
        policy_files,
        &app_root,
        params.color,
        &mut report,
    );

    // 5. App configs (hard error on invalid deploy targets).
    if !(had_invalid_env_type && env_types.is_empty() && params.config_targets.is_none()) {
        check_configs(
            &app_root,
            &rendered.meta,
            &env_types,
            &env_names,
            params.config_targets.as_deref(),
            &mut report,
        );
    }

    // 6. Packaging & image configuration.
    let mut service_builds: HashMap<String, ServiceBuild> = HashMap::new();
    let mut bun_locally: HashSet<String> = HashSet::new();
    for svc in &out.metadata.services {
        let root_dir = PathBuf::from(&svc.root_dir);
        let routes = derived.services.remove(&svc.name).unwrap_or_default();
        let bun = matches!(
            &svc.build,
            BuildConfig::TypeScript(ts) if ts.runtime == encore_parser::ir::JsRuntime::Bun
        );
        if matches!(svc.build, BuildConfig::TypeScript(_))
            && !bun
            && crate::daemon::js::starts_bun(&svc.run)
        {
            bun_locally.insert(svc.name.clone());
        }
        service_builds.insert(
            svc.name.clone(),
            ServiceBuild {
                build: svc.build.clone(),
                hooks: svc.build_hooks.clone(),
                lang: svc.lang,
                root_dir,
                docker: svc.docker.clone(),
                ts_entry: None,
                bun,
                routes,
                hosts_gateway: svc.hosted_gateway().is_some(),
                named: named_by(meta, &svc.name),
                workers: svc.workers.clone(),
                main: svc.has_main_process(),
                python_entry: match &svc.run {
                    encore_parser::ir::RunConfig::Python(p) => p.entry.clone(),
                    _ => None,
                },
                args: svc.args.clone(),
            },
        );
    }

    let frontend_builds: BTreeMap<String, FrontendBuild> = out
        .metadata
        .frontends
        .iter()
        .map(|fe| {
            (
                fe.name.clone(),
                FrontendBuild {
                    build: fe.build.clone(),
                    hooks: fe.build_hooks.clone(),
                    lang: fe.lang,
                    root_dir: app_root.join(&fe.root_dir),
                    output: fe.output.clone(),
                    exclude: fe.exclude.clone(),
                    serving: fe.serving.clone(),
                    gateways: fe.gateways.clone(),
                },
            )
        })
        .collect();

    if let Some(file) = &build_env {
        let unknown = file.unknown(|unit| {
            service_builds.contains_key(unit) || frontend_builds.contains_key(unit)
        });
        if !unknown.is_empty() {
            let names: Vec<String> = unknown.iter().map(|u| format!("{u:?}")).collect();
            report.warn(
                "env",
                format!(
                    "`--build-env` defines variables for unknown service or static frontend: {}",
                    names.join(", ")
                ),
                None,
                None,
            );
        }
    }

    let selected_services = match &service_set {
        Some(expr) => match svcset::eval(expr, meta) {
            Ok(mut names) => {
                names.sort();
                names
            }
            Err(err) => {
                report.error(
                    "packaging",
                    format!("invalid service selection: {err}"),
                    None,
                    None,
                );
                Vec::new()
            }
        },
        None => {
            let mut names: Vec<String> = service_builds.keys().cloned().collect();
            names.sort();
            names
        }
    };

    if selected_services.is_empty() && frontend_builds.is_empty() && rendered.error_count == 0 {
        report.error(
            "packaging",
            "no services or static frontends found to build",
            None,
            None,
        );
    }

    let images = check_packaging(
        &app_root,
        &selected_services,
        &service_builds,
        &bun_locally,
        params.build_config.as_deref(),
        params.group_by_base_image,
        &mut report,
    );

    if let Some(path) = &params.infra_config {
        match super::infra_config::load(path, &images, meta) {
            Ok(configs) => {
                for (image, cfg) in configs {
                    let defaults = cfg.defaults();
                    if !defaults.is_empty() {
                        report.infra_defaults.insert(image.clone(), defaults);
                    }
                    report
                        .infra_variables
                        .insert(image.clone(), cfg.variables());
                    report.infra_configs.insert(image, cfg.path);
                }
            }
            Err(errors) => {
                for err in errors {
                    report.error("config", err, None, None);
                }
            }
        }
    }

    // 7. Dependency & install planning (plan only, no install).
    check_dependencies(
        &app_root,
        &selected_services,
        &out.metadata.services,
        &out.metadata.frontends,
        &mut report,
    );

    // 8. `.env` hygiene (local-only vars in `.env.local`).
    check_dotenv_hygiene(&app_root, &selected_services, &service_builds, &mut report);

    // 9. Static frontend manifests & database migrations.
    check_frontends(&out.metadata.frontends, &mut report);
    check_migrations(&out.metadata.resources, &app_root, &mut report);

    // 10. Git / clean-checkout hygiene (untracked or gitignored critical files).
    check_git_hygiene(
        &app_root,
        &out.metadata.services,
        &out.metadata.frontends,
        &out.metadata.resources,
        &rendered.meta,
        &mut report,
    );

    report.sort();
    CheckOutcome {
        report,
        parsed: summary,
    }
}

/// Collects every secret the app needs at runtime: declared in code (from
/// `meta` and `secret_decls`), referenced via `${secret:...}` in `.env` files,
/// or referenced via secret-typed fields in app configs.
fn collect_required_secrets(
    meta: &metapb::Data,
    decls: &[encore_parser::secrets::SecretDecl],
) -> BTreeMap<Key, Requirement> {
    let mut required = BTreeMap::new();
    for decl in decls {
        required
            .entry(Declared::key_of(decl))
            .or_insert_with(|| Requirement::Optional(Vec::new()))
            .add(decl.optional, decl.required_in.as_deref());
    }

    if let Some(resources) = &meta.resources {
        // Metadata also includes the declarations above, once per key.
        for (key, secret) in &resources.secrets {
            required.entry(Key::of_cloud(key)).or_insert_with(|| {
                let mut requirement = Requirement::Optional(Vec::new());
                requirement.add(
                    secret.optional,
                    secret.required_in.as_ref().map(|set| set.source.as_str()),
                );
                requirement
            });
        }

        // A template needs a value even for an optional secret. Resolve root
        // variables after service overrides, in the scope of each reader.
        for service in resources.services.keys() {
            let vars = crate::daemon::meta_dotenv(Some(meta), Some(service));
            for name in vars.values().flat_map(|value| value.secrets()) {
                let mut key = Key {
                    service: Some(service.clone()),
                    name: name.to_string(),
                };
                if !required.contains_key(&key) {
                    key.service = None;
                }
                required.insert(key, Requirement::Always);
            }
        }
    }

    required
}

/// Checks static invariants enforced by `platform/server/core/infra/need/model_v2.go`.
fn check_need_invariants(
    meta: &metapb::Data,
    frontends: &[encore_parser::ir::Frontend],
    secret_decls: &[encore_parser::secrets::SecretDecl],
    report: &mut Report,
) {
    // 1. Secret scope collisions: a secret name cannot be both service-scoped
    //    and app-wide (shared/global) across the app (model_v2.go:815).
    let mut scopes_by_name: BTreeMap<&str, BTreeSet<&'static str>> = BTreeMap::new();
    for decl in secret_decls {
        let kind = match decl.scope {
            SecretScope::Service => "service",
            SecretScope::Shared => "shared",
            SecretScope::Global => "global",
        };
        scopes_by_name.entry(&decl.name).or_default().insert(kind);
    }
    for (name, scopes) in scopes_by_name {
        if scopes.len() > 1 {
            let list: Vec<&str> = scopes.into_iter().collect();
            report.error(
                "secrets",
                format!(
                    "secret {name:?} is declared with conflicting scopes ({}); a secret name must have one scope across the app",
                    list.join(", ")
                ),
                None,
                None,
            );
        }
    }

    let Some(resources) = &meta.resources else {
        return;
    };

    // 2. Gateway routes must target declared services that serve requests (not workers_only).
    for (gw_name, gw) in &resources.gateways {
        for route in &gw.routes {
            match resources.services.get(&route.service) {
                None => report.error(
                    "gateway",
                    format!(
                        "gateway {gw_name:?} routes {:?} to unknown service {:?}",
                        route.path, route.service
                    ),
                    None,
                    None,
                ),
                Some(svc) if svc.def.as_ref().is_some_and(|d| d.workers_only) => report.error(
                    "gateway",
                    format!(
                        "gateway {gw_name:?} routes {:?} to service {:?}, which only runs Workers",
                        route.path, route.service
                    ),
                    None,
                    None,
                ),
                Some(_) => {}
            }
        }
    }

    // 3. Static frontends must only reference declared gateways.
    for fe in frontends {
        for gw_name in &fe.gateways {
            if !resources.gateways.contains_key(gw_name) {
                report.error(
                    "frontend",
                    format!(
                        "static frontend {:?} references gateway {gw_name:?}, which the app does not declare",
                        fe.name
                    ),
                    None,
                    None,
                );
            }
        }
    }

    // 4. Pub/Sub subscriptions must reference declared topics and (if worker-assigned) declared workers.
    for sub in resources.pubsub_subscriptions.values() {
        if !resources.pubsub_topics.contains_key(&sub.topic) {
            report.error(
                "pubsub",
                format!(
                    "subscription {:?} subscribes to topic {:?}, which the app does not declare",
                    sub.name, sub.topic
                ),
                None,
                None,
            );
        }
        if let Some(def) = &sub.def
            && let Some(worker) = &def.worker
        {
            match resources.services.get(&def.service_name) {
                None => report.error(
                    "pubsub",
                    format!(
                        "subscription {:?} is consumed by worker {:?} on unknown service {:?}",
                        sub.name, worker, def.service_name
                    ),
                    None,
                    None,
                ),
                Some(svc) => {
                    let has_worker = svc
                        .def
                        .as_ref()
                        .is_some_and(|d| d.workers.iter().any(|w| &w.name == worker));
                    if !has_worker {
                        report.error(
                            "pubsub",
                            format!(
                                "subscription {:?} is consumed by worker {worker:?}, which service {:?} does not declare",
                                sub.name, def.service_name
                            ),
                            None,
                            None,
                        );
                    }
                }
            }
        }
    }
}

/// Evaluates app policies, mirroring `encore policy check`.
fn check_policies(
    policy: &encore_parser::ir::PolicyReport,
    files: Vec<encore_parser::FileInput>,
    app_root: &Path,
    color: bool,
    report: &mut Report,
) {
    let rel_files = parser::relative_files(files, app_root);
    let renderer = if color {
        DiagnosticRenderer::styled()
    } else {
        DiagnosticRenderer::plain()
    };
    let rendered = parser::policy_report(policy, &rel_files, &renderer);
    for finding in rendered.findings {
        let detail = (!finding.rendered.is_empty()).then_some(finding.rendered);
        let label = if finding.policy.is_empty() {
            finding.message
        } else {
            format!("policy {:?}: {}", finding.policy, finding.message)
        };
        if finding.blocking {
            report.error("policy", label, detail, None);
        } else {
            report.warn("policy", label, detail, None);
        }
    }
}

/// Validates app config files for the requested environment target(s).
fn check_configs(
    app_root: &Path,
    meta: &encore_parser::AppProto,
    env_types: &[EnvType],
    env_names: &[String],
    config_targets: Option<&[ConfigTarget]>,
    report: &mut Report,
) {
    let (listing, services, decls) = config::listing(app_root, meta);
    if decls.is_empty() {
        return;
    }

    let resolve_targets = |targets: &[ConfigTarget]| -> files::Check {
        let mut out = files::Check::default();
        for item in targets {
            let target = Target {
                env_type: item.env_type,
                env_name: item.env_name.clone(),
                user_override: item.env_type == EnvType::Local,
            };
            let resolution = files::resolve(&listing, app_root, &services, &decls, &target);
            for d in resolution.diagnostics {
                match out.diagnostics.iter_mut().find(|(seen, _)| *seen == d) {
                    Some((_, envs)) => {
                        if !envs.contains(&item.label) {
                            envs.push(item.label.clone());
                        }
                    }
                    None => out.diagnostics.push((d, vec![item.label.clone()])),
                }
            }
            out.environments.push(item.label.clone());
        }
        out
    };

    let check = if let Some(explicit) = config_targets {
        resolve_targets(explicit)
    } else {
        match (env_types.is_empty(), env_names.is_empty()) {
            (false, false) => {
                let mut targets = Vec::with_capacity(env_types.len() * env_names.len());
                for &t in env_types {
                    for name in env_names {
                        targets.push(ConfigTarget {
                            label: format!("{}@{name}", t.as_str()),
                            env_type: t,
                            env_name: name.clone(),
                        });
                    }
                }
                resolve_targets(&targets)
            }
            (false, true) => {
                let targets: Vec<ConfigTarget> = env_types
                    .iter()
                    .map(|&t| ConfigTarget {
                        label: t.as_str().to_string(),
                        env_type: t,
                        env_name: String::new(),
                    })
                    .collect();
                resolve_targets(&targets)
            }
            (true, false) => {
                let envs: Vec<Environment> = env_names
                    .iter()
                    .map(|name| Environment::Name(name.clone()))
                    .collect();
                files::check_with(&envs, &decls, |target| {
                    files::resolve(&listing, app_root, &services, &decls, target)
                })
            }
            (true, true) => {
                // Check every deployable environment type (`development`, `preview`,
                // `production`) plus every `@<name>` overlay present on disk.
                let names = files::env_names(listing.all().map(|f| f.path.as_path()), &decls);
                let mut envs: Vec<Environment> = files::NAMED_TYPES
                    .into_iter()
                    .map(Environment::Type)
                    .collect();
                envs.extend(names.into_iter().map(Environment::Name));
                files::check_with(&envs, &decls, |target| {
                    files::resolve(&listing, app_root, &services, &decls, target)
                })
            }
        }
    };

    for (diag, envs) in &check.diagnostics {
        let mut rel_diag = diag.clone();
        if let Some(file) = &rel_diag.file
            && let Ok(rel) = file.strip_prefix(app_root)
        {
            rel_diag.file = Some(rel.to_path_buf());
        }
        let (_, rendered) = config::render(&rel_diag);
        let msg = if envs.is_empty() {
            rendered
        } else {
            format!("{rendered} [{}]", envs.join(", "))
        };
        match diag.severity {
            ConfigSeverity::Error => report.error(
                "config",
                msg,
                None,
                Some("run `encore config check` to inspect config layers".to_string()),
            ),
            ConfigSeverity::Warning => report.warn("config", msg, None, None),
        }
    }
}

/// Checks image grouping, base images, entrypoints, and runtime mismatches.
fn check_packaging(
    app_root: &Path,
    selected: &[String],
    services: &HashMap<String, ServiceBuild>,
    bun_locally: &HashSet<String>,
    build_config: Option<&Path>,
    group_by_base_image: bool,
    report: &mut Report,
) -> Vec<images::Image> {
    if selected.is_empty() {
        return Vec::new();
    }

    // Resolve images (groups or by base image).
    let resolved_images = if group_by_base_image {
        let pairs = selected
            .iter()
            .filter_map(|name| Some((name.as_str(), services.get(name)?)));
        images::group_by_base(packaging::grouping_bases(pairs))
    } else {
        let loaded = match build_config {
            Some(path) => images::load_named_groups(path),
            None => images::load_groups(&app_root.join("encore.build.toml")),
        };
        match loaded {
            Ok(groups) => {
                let mut all_services: Vec<String> = services.keys().cloned().collect();
                all_services.sort();
                match images::resolve_images(&groups, &all_services) {
                    Ok(all_images) => {
                        let sel: HashSet<&str> = selected.iter().map(String::as_str).collect();
                        all_images
                            .into_iter()
                            .filter(|img| img.members.iter().any(|m| sel.contains(m.as_str())))
                            .collect()
                    }
                    Err(err) => {
                        report.error("packaging", err, None, None);
                        Vec::new()
                    }
                }
            }
            Err(err) => {
                report.error("packaging", err, None, None);
                Vec::new()
            }
        }
    };

    // Validate shared base image for every image group.
    for image in &resolved_images {
        let members: Vec<(&str, &ServiceBuild)> = image
            .members
            .iter()
            .filter_map(|name| Some((name.as_str(), services.get(name)?)))
            .collect();
        match packaging::shared_base_image(&image.name, members) {
            Ok(base) => {
                if base.trim().is_empty() || base.chars().any(char::is_whitespace) {
                    report.error(
                        "packaging",
                        format!(
                            "image {:?} has invalid base image reference {base:?}",
                            image.name
                        ),
                        None,
                        None,
                    );
                }
            }
            Err(err) => {
                report.error("packaging", err.to_string(), None, None);
            }
        }
    }

    // Per-service checks.
    for name in selected {
        let Some(spec) = services.get(name) else {
            continue;
        };

        // Entrypoint / start command checks for services without a built-in default.
        let has_explicit_start = spec
            .docker
            .as_ref()
            .and_then(|d| d.entrypoint.as_ref())
            .is_some_and(|ep| !ep.is_empty());

        if spec.main && !has_explicit_start {
            match &spec.build {
                BuildConfig::Custom(_) | BuildConfig::Script(_) => {
                    report.error(
                        "packaging",
                        format!(
                            "service {name:?}: this build has no default start command; set \"start\": [\"...\"] in encore.service.json"
                        ),
                        None,
                        None,
                    );
                }
                BuildConfig::Python(_)
                    if spec.python_entry.is_none()
                        && strategy::detect_python_entry(&spec.root_dir).is_none() =>
                {
                    report.error(
                        "packaging",
                        format!(
                            "service {name:?}: no Python entry file detected and no \"start\" command configured in encore.service.json"
                        ),
                        None,
                        None,
                    );
                }
                _ => {}
            }
        }

        // Worker entrypoint checks.
        for worker in &spec.workers {
            let has_worker_start = worker
                .docker_entrypoint
                .as_ref()
                .is_some_and(|ep| !ep.is_empty());
            let needs_explicit =
                matches!(spec.build, BuildConfig::Custom(_) | BuildConfig::Script(_))
                    || worker.entry.is_none();
            if needs_explicit && !has_worker_start {
                report.error(
                    "packaging",
                    format!(
                        "worker {name}.{}: this build has no default start command; set \"start\": [\"...\"] in the worker's entry in encore.service.json",
                        worker.name
                    ),
                    None,
                    None,
                );
            }
        }

        // Bun locally vs Node in container image.
        if bun_locally.contains(name) {
            report.warn(
                "packaging",
                format!(
                    "service {name:?} runs on Bun locally, but its container image defaults to Node"
                ),
                None,
                Some("set \"runtime\": \"bun\" under \"build\" in encore.service.json to run it on Bun".to_string()),
            );
        }

        // Pinned version outside the shared runtime image matrix.
        let has_own_base = spec
            .docker
            .as_ref()
            .and_then(|d| d.base_image.as_ref())
            .is_some();
        if !has_own_base && let packaging::BaseChoice::Image(base) = packaging::base_choice(spec) {
            report.warn(
                "packaging",
                format!(
                    "service {name:?} pins a runtime version not in Encore's shared runtime image matrix; it will use {base} in its own container"
                ),
                None,
                None,
            );
        }
    }
    resolved_images
}

/// Checks dependency manifests and install plans without running any package manager.
fn check_dependencies(
    app_root: &Path,
    selected: &[String],
    services: &[encore_parser::ir::Service],
    frontends: &[encore_parser::ir::Frontend],
    report: &mut Report,
) {
    let sel: HashSet<&str> = selected.iter().map(String::as_str).collect();
    let repo_root = crate::git::repo_root(app_root).ok().flatten();
    let search_stop = repo_root.as_deref().unwrap_or(app_root);

    // 1. JavaScript/TypeScript install planning (`js_install::plan`).
    let mut js_targets = Vec::new();
    for svc in services {
        if sel.contains(svc.name.as_str())
            && let Some(target) = js_install::of_service(svc)
        {
            js_targets.push(target);
        }
    }
    for fe in frontends {
        if let Some(target) = js_install::of_frontend(fe) {
            js_targets.push(target);
        }
    }

    if !js_targets.is_empty() {
        match js_install::plan(app_root, &js_targets) {
            Ok(installs) => {
                let mut checked_dirs = HashSet::new();
                for install in installs {
                    if !checked_dirs.insert(install.dir.clone()) {
                        continue;
                    }
                    // Skip lockfile warning when using a custom install command.
                    let default_pkg_mgr = matches!(
                        install.cmd.first().map(String::as_str),
                        Some("npm" | "pnpm" | "yarn" | "bun")
                    );
                    if default_pkg_mgr && !has_js_lockfile(&install.dir) {
                        report.warn(
                            "deps",
                            format!(
                                "no JavaScript lockfile found in {} (for {}); dependencies are not pinned",
                                display_rel(&install.dir, app_root),
                                install.services.join(", ")
                            ),
                            None,
                            Some("commit a lockfile (package-lock.json, pnpm-lock.yaml, yarn.lock, or bun.lock) for reproducible builds".to_string()),
                        );
                    }
                }
            }
            Err(refused) => {
                let msg = if refused.services.is_empty() {
                    refused.why
                } else {
                    format!("{}: {}", refused.services.join(", "), refused.why)
                };
                report.error("deps", msg, None, None);
            }
        }
    }

    // 2. Per-language manifest & lockfile checks.
    for svc in services {
        if !sel.contains(svc.name.as_str()) {
            continue;
        }
        let root = Path::new(&svc.root_dir);
        match svc.lang {
            ServiceLang::Go => {
                if !has_file_upwards(root, search_stop, "go.mod") {
                    report.error(
                        "deps",
                        format!(
                            "Go service {:?} has no go.mod in {} or any parent directory",
                            svc.name,
                            display_rel(root, app_root)
                        ),
                        None,
                        None,
                    );
                }
            }
            ServiceLang::Rust => {
                if !has_file_upwards(root, search_stop, "Cargo.toml") {
                    report.error(
                        "deps",
                        format!(
                            "Rust service {:?} has no Cargo.toml in {} or any parent directory",
                            svc.name,
                            display_rel(root, app_root)
                        ),
                        None,
                        None,
                    );
                } else if !has_file_upwards(root, search_stop, "Cargo.lock") {
                    report.warn(
                        "deps",
                        format!(
                            "Rust service {:?} has no Cargo.lock; dependencies are not pinned",
                            svc.name
                        ),
                        None,
                        None,
                    );
                }
            }
            ServiceLang::Python => {
                let tool = PythonTool::detect(root);
                if tool == PythonTool::Plain && !root.join("requirements.txt").exists() {
                    report.warn(
                        "deps",
                        format!(
                            "Python service {:?} has no lockfile or requirements.txt; dependencies are not pinned",
                            svc.name
                        ),
                        None,
                        None,
                    );
                } else if root.join("pyproject.toml").exists()
                    && !has_file_upwards(root, search_stop, "uv.lock")
                    && !root.join("poetry.lock").exists()
                    && !root.join("requirements.txt").exists()
                {
                    report.warn(
                        "deps",
                        format!(
                            "Python service {:?} has pyproject.toml without uv.lock; dependencies are not pinned",
                            svc.name
                        ),
                        None,
                        Some("run `uv lock` and commit uv.lock for reproducible builds".to_string()),
                    );
                }
            }
            ServiceLang::TypeScript => {}
        }
    }
}

fn has_js_lockfile(dir: &Path) -> bool {
    [
        "package-lock.json",
        "pnpm-lock.yaml",
        "yarn.lock",
        "bun.lock",
        "bun.lockb",
    ]
    .iter()
    .any(|name| dir.join(name).is_file())
}

fn has_file_upwards(start: &Path, stop: &Path, filename: &str) -> bool {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        if dir.join(filename).is_file() {
            return true;
        }
        if dir == stop {
            break;
        }
        cur = dir.parent();
    }
    false
}

/// Checks for `.env.local` variables that are missing from `.env` (since
/// `.env.local` is excluded from builds and deploys).
fn check_dotenv_hygiene(
    app_root: &Path,
    selected: &[String],
    services: &HashMap<String, ServiceBuild>,
    report: &mut Report,
) {
    let mut dirs: Vec<(Option<&str>, PathBuf)> = vec![(None, app_root.to_path_buf())];
    for name in selected {
        if let Some(spec) = services.get(name) {
            dirs.push((Some(name.as_str()), spec.root_dir.clone()));
        }
    }

    for (svc, dir) in dirs {
        let local_path = dir.join(".env.local");
        if !local_path.is_file() {
            continue;
        }
        let Ok(local_text) = std::fs::read_to_string(&local_path) else {
            continue;
        };
        let local_keys = dotenv_keys(&local_text);
        if local_keys.is_empty() {
            continue;
        }
        let shared_keys = std::fs::read_to_string(dir.join(".env"))
            .map(|text| dotenv_keys(&text))
            .unwrap_or_default();
        let only_local: Vec<&str> = local_keys
            .iter()
            .filter(|k| !shared_keys.contains(*k))
            .map(String::as_str)
            .collect();
        if !only_local.is_empty() {
            let where_label = match svc {
                Some(name) => format!("service {name:?}'s .env.local"),
                None => ".env.local".to_string(),
            };
            report.warn(
                "env",
                format!(
                    "{where_label} defines variable(s) not present in .env: {}",
                    only_local.join(", ")
                ),
                None,
                Some(".env.local is excluded from builds and deploys; define defaults in .env or set them in Encore Cloud".to_string()),
            );
        }
    }
}

/// Extracts variable names defined in a `.env` file (best-effort, skips comments/blank lines).
fn dotenv_keys(text: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let rest = trimmed
            .strip_prefix("export ")
            .unwrap_or(trimmed)
            .trim_start();
        if let Some((key, _)) = rest.split_once('=') {
            let key = key.trim();
            if !key.is_empty() && !key.contains(char::is_whitespace) {
                keys.insert(key.to_string());
            }
        }
    }
    keys
}

/// Checks static frontend build globs and configuration.
fn check_frontends(frontends: &[encore_parser::ir::Frontend], report: &mut Report) {
    for fe in frontends {
        for pattern in &fe.exclude {
            let pat = pattern
                .strip_prefix('!')
                .unwrap_or(pattern)
                .trim_start_matches('/');
            if let Err(err) = globset::Glob::new(pat) {
                report.error(
                    "frontend",
                    format!(
                        "static frontend {:?} has invalid build.exclude glob {pattern:?}: {err}",
                        fe.name
                    ),
                    None,
                    None,
                );
            }
        }
    }
}

/// Checks SQL and ClickHouse migration directories and files, matching
/// `compile-v2/artifacts.go`.
fn check_migrations(
    resources: &[encore_parser::ResourceInfo],
    app_root: &Path,
    report: &mut Report,
) {
    for info in resources {
        let (kind, name, configured_path, resolved_dir) = match &info.resource {
            Resource::SqlDatabase(db) => (
                "SQL database",
                db.name.as_str(),
                db.migrations_path.as_deref(),
                db.migrations_dir.as_deref(),
            ),
            Resource::ClickHouseDatabase(db) => (
                "ClickHouse database",
                db.name.as_str(),
                db.migrations_path.as_deref(),
                db.migrations_dir.as_deref(),
            ),
            _ => continue,
        };

        let Some(dir_str) = resolved_dir else {
            continue;
        };
        let dir = Path::new(dir_str);
        if !dir.is_dir() {
            report.error(
                "migration",
                format!(
                    "{kind} {name:?} migrations directory does not exist: {}",
                    display_rel(dir, app_root)
                ),
                None,
                None,
            );
            continue;
        }

        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(err) => {
                report.error(
                    "migration",
                    format!(
                        "cannot read {kind} {name:?} migrations directory {}: {err}",
                        display_rel(dir, app_root)
                    ),
                    None,
                    None,
                );
                continue;
            }
        };

        let mut up_numbers: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        let mut up_count = 0usize;

        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let file_name = entry.file_name().to_string_lossy().into_owned();
            if let Some(num) = parse_up_migration_number(&file_name) {
                up_count += 1;
                up_numbers.entry(num).or_default().push(file_name.clone());
                if let Ok(content) = std::fs::read_to_string(entry.path())
                    && content.trim().is_empty()
                {
                    report.warn(
                        "migration",
                        format!(
                            "{kind} {name:?}: migration file {} is empty",
                            display_rel(&entry.path(), app_root)
                        ),
                        None,
                        None,
                    );
                }
            } else if is_down_migration(&file_name) {
                continue;
            } else if file_name.ends_with(".sql") {
                report.warn(
                    "migration",
                    format!(
                        "{kind} {name:?}: {} does not match `{{number}}_{{description}}.up.sql` and will be ignored during deploy",
                        display_rel(&entry.path(), app_root)
                    ),
                    None,
                    None,
                );
            }
        }

        for (num, files) in up_numbers {
            if files.len() > 1 {
                let mut sorted = files;
                sorted.sort();
                report.error(
                    "migration",
                    format!(
                        "{kind} {name:?} has duplicate up-migration number {num}: {}",
                        sorted.join(", ")
                    ),
                    None,
                    None,
                );
            }
        }

        if configured_path.is_some() && up_count == 0 {
            report.warn(
                "migration",
                format!(
                    "{kind} {name:?} migrations directory {} contains no `.up.` migration files",
                    display_rel(dir, app_root)
                ),
                None,
                None,
            );
        }
    }
}

/// Mirrors `compile-v2/artifacts.go:parseUpMigration`.
fn parse_up_migration_number(filename: &str) -> Option<u64> {
    let (number, rest) = filename.split_once('_')?;
    let n: u64 = number.parse().ok()?;
    let up = rest.rfind(".up.")?;
    if rest.rfind(".down.").is_some_and(|down| down > up) {
        return None;
    }
    Some(n)
}

fn is_down_migration(filename: &str) -> bool {
    let Some((number, rest)) = filename.split_once('_') else {
        return false;
    };
    number.parse::<u64>().is_ok() && rest.contains(".down.")
}

/// Warns when critical files the build depends on are untracked or gitignored
/// (since Encore Cloud builds from a git archive of the pushed commit).
fn check_git_hygiene(
    app_root: &Path,
    services: &[encore_parser::ir::Service],
    frontends: &[encore_parser::ir::Frontend],
    resources: &[encore_parser::ResourceInfo],
    meta: &encore_parser::AppProto,
    report: &mut Report,
) {
    let Ok(Some(repo_root)) = crate::git::repo_root(app_root) else {
        return;
    };
    let repo_root = encore_lib::paths::canonicalize(&repo_root).unwrap_or(repo_root);

    let mut critical: Vec<PathBuf> = Vec::new();
    for f in [
        app_root.join("encore.app.json"),
        app_root.join("encore.build.toml"),
    ] {
        if f.is_file() {
            critical.push(f);
        }
    }
    for svc in services {
        let dir = Path::new(&svc.root_dir);
        for name in [
            "encore.service.json",
            "package.json",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            "bun.lockb",
            "go.mod",
            "go.sum",
            "Cargo.toml",
            "Cargo.lock",
            "pyproject.toml",
            "uv.lock",
            "requirements.txt",
        ] {
            let p = dir.join(name);
            if p.is_file() {
                critical.push(p);
            }
        }
    }
    for fe in frontends {
        let dir = app_root.join(&fe.root_dir);
        for name in [
            "encore.frontend.json",
            "package.json",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            "bun.lockb",
        ] {
            let p = dir.join(name);
            if p.is_file() {
                critical.push(p);
            }
        }
    }
    // Non-user config files.
    let (listing, _, _) = config::listing(app_root, meta);
    for file in listing.all() {
        let name = file
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !name.contains(".user.config.") && file.path.is_file() {
            critical.push(file.path.clone());
        }
    }
    // Migration files.
    for info in resources {
        let migrations = match &info.resource {
            Resource::SqlDatabase(db) => Some(&db.migrations),
            Resource::ClickHouseDatabase(db) => Some(&db.migrations),
            _ => None,
        };
        if let Some(migs) = migrations {
            for m in migs {
                let p = PathBuf::from(&m.path);
                if p.is_file() {
                    critical.push(p);
                }
            }
        }
    }

    // Deduplicate and relativize to repo_root.
    let mut rel_paths: BTreeSet<String> = BTreeSet::new();
    for path in critical {
        let canon = encore_lib::paths::canonicalize(&path).unwrap_or(path);
        if let Ok(rel) = canon.strip_prefix(&repo_root) {
            rel_paths.insert(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    if rel_paths.is_empty() {
        return;
    }

    // Check which critical files are gitignored (single fast git invocation).
    let args_vec: Vec<String> = std::iter::once("check-ignore".to_string())
        .chain(std::iter::once("--".to_string()))
        .chain(rel_paths.iter().cloned())
        .collect();
    let args_ref: Vec<&str> = args_vec.iter().map(String::as_str).collect();
    if let Ok(ignored_out) = crate::git::run(&repo_root, &args_ref) {
        let ignored: Vec<&str> = ignored_out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if !ignored.is_empty() {
            report.warn(
                "git",
                format!(
                    "build-critical file(s) are gitignored and will be missing on Encore Cloud: {}",
                    ignored.join(", ")
                ),
                None,
                None,
            );
        }
    }

    // Check which critical files are untracked.
    if let Ok(untracked_out) =
        crate::git::run(&repo_root, &["ls-files", "--others", "--exclude-standard"])
    {
        let untracked_set: HashSet<&str> = untracked_out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let missing: Vec<&str> = rel_paths
            .iter()
            .map(String::as_str)
            .filter(|p| untracked_set.contains(p))
            .collect();
        if !missing.is_empty() {
            report.warn(
                "git",
                format!(
                    "build-critical file(s) are untracked in git: {}",
                    missing.join(", ")
                ),
                None,
                Some("commit and push these files before deploying".to_string()),
            );
        }
    }
}

fn display_rel(path: &Path, app_root: &Path) -> String {
    path.strip_prefix(app_root)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Renders parser diagnostics, omitting source snippets for `.env` / `.env.local`
/// files so secret-bearing lines cannot leak into terminal or JSON output.
fn render_parse_diagnostics(
    diagnostics: &[encore_parser::ir::Diagnostic],
    files: &[encore_parser::FileInput],
    app_root: &Path,
    color: bool,
) -> Vec<String> {
    let display_files = parser::relative_files(files.to_vec(), app_root);
    let renderer = if color {
        DiagnosticRenderer::styled()
    } else {
        DiagnosticRenderer::plain()
    };
    let touches_dotenv = |d: &encore_parser::ir::Diagnostic| {
        let is_dotenv = |fid: u32| {
            display_files
                .get(fid as usize)
                .is_some_and(|f| f.role == encore_parser::FileRole::DotEnv)
        };
        d.range.as_ref().is_some_and(|r| is_dotenv(r.file_id))
            || d.related
                .iter()
                .any(|n| n.range.as_ref().is_some_and(|r| is_dotenv(r.file_id)))
    };

    diagnostics
        .iter()
        .map(|d| {
            if touches_dotenv(d) {
                render_dotenv_diagnostic(d, &display_files)
            } else {
                renderer.render(d, &display_files)
            }
        })
        .collect()
}

/// Formats a diagnostic referencing a `.env` file using only path, line/column,
/// error code, and a sanitized message — never quoting the file's text.
fn render_dotenv_diagnostic(
    d: &encore_parser::ir::Diagnostic,
    files: &[encore_parser::FileInput],
) -> String {
    let level = match d.severity {
        encore_parser::ir::Severity::Error => "error",
        encore_parser::ir::Severity::Warning => "warning",
    };
    // `InvalidDotEnv` messages from `encore_lib::dotenv::parse_entries` can
    // echo the offending line (e.g. `=secret` or a line missing `=`).
    let message = if d.code == encore_parser::ir::ErrorCode::InvalidDotEnv {
        "invalid dotenv syntax"
    } else {
        d.message.as_str()
    };
    let mut out = format!("{level}[{}]: {message}", d.code.as_str());
    if let Some(range) = &d.range
        && let Some(file) = files.get(range.file_id as usize)
    {
        let (line, col) = line_col(&file.text, range.lo as usize);
        out.push_str(&format!("\n --> {}:{line}:{col}", file.path));
    }
    out
}

/// 1-based `(line, column)` of byte offset `offset` in `text`.
fn line_col(text: &str, offset: usize) -> (usize, usize) {
    let mut end = offset.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut line = 1usize;
    let mut col = 1usize;
    for ch in text[..end].chars() {
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_env_type_aliases() {
        assert_eq!(parse_env_type("local").unwrap(), EnvType::Local);
        assert_eq!(parse_env_type("test").unwrap(), EnvType::Test);
        assert_eq!(parse_env_type("dev").unwrap(), EnvType::Development);
        assert_eq!(parse_env_type("development").unwrap(), EnvType::Development);
        assert_eq!(parse_env_type("persistent").unwrap(), EnvType::Development);
        assert_eq!(parse_env_type("pr").unwrap(), EnvType::Preview);
        assert_eq!(parse_env_type("preview").unwrap(), EnvType::Preview);
        assert_eq!(parse_env_type("ephemeral").unwrap(), EnvType::Preview);
        assert_eq!(parse_env_type("prod").unwrap(), EnvType::Production);
        assert_eq!(parse_env_type("production").unwrap(), EnvType::Production);
        assert!(parse_env_type("staging").is_err());
    }

    #[test]
    fn parses_up_migration_numbers_like_compile_v2() {
        assert_eq!(parse_up_migration_number("1_init.up.sql"), Some(1));
        assert_eq!(parse_up_migration_number("002_add_users.up.sql"), Some(2));
        assert_eq!(parse_up_migration_number("1_init.down.sql"), None);
        assert_eq!(parse_up_migration_number("init.sql"), None);
        assert_eq!(parse_up_migration_number("1_foo.up.bar.down.sql"), None);
    }

    #[test]
    fn checks_minimal_valid_go_app() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("encore.app.json"), r#"{"id": ""}"#).unwrap();
        std::fs::create_dir_all(root.join("hello")).unwrap();
        std::fs::write(
            root.join("hello/encore.service.json"),
            r#"{"name": "hello", "lang": "go"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("hello/go.mod"),
            "module example.com/hello\n\ngo 1.24\n",
        )
        .unwrap();
        std::fs::write(
            root.join("hello/hello.go"),
            "package hello\n\nfunc Ping() {}\n",
        )
        .unwrap();

        let outcome = evaluate(&CheckParams {
            app_root: root.to_path_buf(),
            env_types: Vec::new(),
            env_names: Vec::new(),
            config_targets: None,
            services: None,
            platform: Some("linux/amd64".to_string()),
            build_config: None,
            infra_config: None,
            group_by_base_image: true,
            build_env: None,
            gateway_urls: GatewayUrls::default(),
            color: false,
        });
        assert!(
            outcome.report.valid,
            "unexpected findings: {:?}",
            outcome.report.findings
        );
    }

    #[test]
    fn flags_missing_start_for_custom_service_and_bad_platform() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("encore.app.json"), r#"{"id": ""}"#).unwrap();
        std::fs::create_dir_all(root.join("custom")).unwrap();
        std::fs::write(
            root.join("custom/encore.service.json"),
            r#"{"name": "custom", "lang": "go", "build": {"cmd": ["echo", "build"]}}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("custom/go.mod"),
            "module example.com/custom\n\ngo 1.24\n",
        )
        .unwrap();

        let outcome = evaluate(&CheckParams {
            app_root: root.to_path_buf(),
            env_types: Vec::new(),
            env_names: Vec::new(),
            config_targets: None,
            services: None,
            platform: Some("not-a-platform".to_string()),
            build_config: None,
            infra_config: None,
            group_by_base_image: false,
            build_env: None,
            gateway_urls: GatewayUrls::default(),
            color: false,
        });
        assert!(!outcome.report.valid);
        assert!(
            outcome
                .report
                .findings
                .iter()
                .any(|f| f.severity == Severity::Error && f.message.contains("invalid --platform")),
            "findings: {:?}",
            outcome.report.findings
        );
        assert!(
            outcome
                .report
                .findings
                .iter()
                .any(|f| f.severity == Severity::Error
                    && f.message.contains("no default start command")),
            "findings: {:?}",
            outcome.report.findings
        );
    }

    #[test]
    fn flags_invalid_production_config_and_duplicate_migrations() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("encore.app.json"), r#"{"id": ""}"#).unwrap();
        std::fs::create_dir_all(root.join("svc/migrations")).unwrap();
        std::fs::write(
            root.join("svc/encore.service.json"),
            r#"{"name": "svc", "lang": "go"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("svc/go.mod"),
            "module example.com/svc\n\ngo 1.24\n",
        )
        .unwrap();
        std::fs::write(
            root.join("svc/db.go"),
            r#"package svc

import (
	"sdk.encore.dev/v2/config"
	"sdk.encore.dev/v2/storage/postgres"
)

type Settings struct {
	MaxItems int `json:"max_items"`
}

var settings = config.New[Settings]("settings")

var db = postgres.NewDatabase("svc", postgres.DatabaseConfig{
	Migrations: "./migrations",
})
"#,
        )
        .unwrap();
        std::fs::write(root.join("svc/settings.config.toml"), "max_items = 10\n").unwrap();
        std::fs::write(
            root.join("svc/settings.production.config.toml"),
            "max_items = \"not-an-int\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("svc/migrations/1_first.up.sql"),
            "CREATE TABLE a (id INT);\n",
        )
        .unwrap();
        std::fs::write(
            root.join("svc/migrations/01_dup.up.sql"),
            "CREATE TABLE b (id INT);\n",
        )
        .unwrap();
        std::fs::write(root.join("svc/migrations/stray.sql"), "SELECT 1;\n").unwrap();

        let outcome = evaluate(&CheckParams {
            app_root: root.to_path_buf(),
            env_types: vec!["production".to_string()],
            env_names: Vec::new(),
            config_targets: None,
            services: None,
            platform: None,
            build_config: None,
            infra_config: None,
            group_by_base_image: false,
            build_env: None,
            gateway_urls: GatewayUrls::default(),
            color: false,
        });
        assert!(!outcome.report.valid);
        assert!(
            outcome.report.findings.iter().any(|f| {
                f.severity == Severity::Error
                    && f.category == "config"
                    && f.message.contains("production")
            }),
            "findings: {:?}",
            outcome.report.findings
        );
        assert!(
            outcome.report.findings.iter().any(|f| {
                f.severity == Severity::Error
                    && f.category == "migration"
                    && f.message.contains("duplicate up-migration number 1")
            }),
            "findings: {:?}",
            outcome.report.findings
        );
        assert!(
            outcome.report.findings.iter().any(|f| {
                f.severity == Severity::Warning
                    && f.category == "migration"
                    && f.message.contains("stray.sql")
            }),
            "findings: {:?}",
            outcome.report.findings
        );
    }

    #[test]
    fn flags_env_local_variables_missing_from_env() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("encore.app.json"), r#"{"id": ""}"#).unwrap();
        std::fs::write(root.join(".env"), "SHARED=1\n").unwrap();
        std::fs::write(root.join(".env.local"), "SHARED=2\nLOCAL_ONLY=secret\n").unwrap();
        std::fs::create_dir_all(root.join("svc")).unwrap();
        std::fs::write(
            root.join("svc/encore.service.json"),
            r#"{"name": "svc", "lang": "go"}"#,
        )
        .unwrap();
        std::fs::write(
            root.join("svc/go.mod"),
            "module example.com/svc\n\ngo 1.24\n",
        )
        .unwrap();

        let outcome = evaluate(&CheckParams {
            app_root: root.to_path_buf(),
            env_types: Vec::new(),
            env_names: Vec::new(),
            config_targets: None,
            services: None,
            platform: None,
            build_config: None,
            infra_config: None,
            group_by_base_image: false,
            build_env: None,
            gateway_urls: GatewayUrls::default(),
            color: false,
        });
        assert!(outcome.report.valid);
        assert!(
            outcome.report.findings.iter().any(|f| {
                f.severity == Severity::Warning
                    && f.category == "env"
                    && f.message.contains("LOCAL_ONLY")
            }),
            "findings: {:?}",
            outcome.report.findings
        );
    }

    #[test]
    fn redacts_malformed_dotenv_diagnostics() {
        let sentinel = "sk_live_super_secret_token_987654";
        for (idx, content) in [
            format!("API_TOKEN=\"{sentinel}\n"),
            format!("={sentinel}\n"),
            format!("{sentinel}\n"),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::write(root.join("encore.app.json"), r#"{"id": ""}"#).unwrap();
            std::fs::write(root.join(".env"), &content).unwrap();
            std::fs::create_dir_all(root.join("svc")).unwrap();
            std::fs::write(
                root.join("svc/encore.service.json"),
                r#"{"name": "svc", "lang": "go"}"#,
            )
            .unwrap();
            std::fs::write(
                root.join("svc/go.mod"),
                "module example.com/svc\n\ngo 1.24\n",
            )
            .unwrap();

            let outcome = evaluate(&CheckParams {
                app_root: root.to_path_buf(),
                env_types: Vec::new(),
                env_names: Vec::new(),
                config_targets: None,
                services: None,
                platform: None,
                build_config: None,
                infra_config: None,
                group_by_base_image: false,
                build_env: None,
                gateway_urls: GatewayUrls::default(),
                color: false,
            });
            assert!(!outcome.report.valid, "case #{idx} should fail");
            let text = render_report(&outcome.report, "build check", false);
            let json = serde_json::to_string(&outcome.report).unwrap();
            assert!(
                text.contains(".env:1:1"),
                "case #{idx}: expected file:line:col in output:\n{text}"
            );
            assert!(
                !text.contains(sentinel),
                "case #{idx}: dotenv value leaked into text output"
            );
            assert!(
                !json.contains(sentinel),
                "case #{idx}: dotenv value leaked into JSON output"
            );
        }
    }

    #[test]
    fn renders_grouped_report_with_errors_before_warnings() {
        let mut report = Report::new();
        // Add warnings before errors and warning-only areas before error areas
        // to verify grouping & ordering.
        report.warn("git", "you have uncommitted changes", None, None);
        report.warn(
            "secrets",
            "secret \"StripeKey\" has no `local` value",
            None,
            Some("run `encore secret set --type local StripeKey`".to_string()),
        );
        report.error(
            "parse",
            "1 parse error found while parsing the app",
            Some("error[E0001]: bad ref\n  --> svc/main.go:1:1\n".to_string()),
            None,
        );
        report.error(
            "secrets",
            "secret \"StripeKey\" has no value for \"production\"",
            None,
            Some("run `encore secret set --env production StripeKey`".to_string()),
        );
        report.warn(
            "deps",
            "Rust service \"search\" has no Cargo.lock",
            None,
            None,
        );

        report.sort();
        let rendered = render_report(&report, "deploy check (production)", false);
        assert_eq!(
            rendered,
            concat!(
                "Parsing (1 error)\n",
                "  ✗ 1 parse error found while parsing the app\n",
                "      error[E0001]: bad ref\n",
                "        --> svc/main.go:1:1\n",
                "\n",
                "Secrets (1 error, 1 warning)\n",
                "  ✗ secret \"StripeKey\" has no value for \"production\"\n",
                "    hint: run `encore secret set --env production StripeKey`\n",
                "  ! secret \"StripeKey\" has no `local` value\n",
                "    hint: run `encore secret set --type local StripeKey`\n",
                "\n",
                "Dependencies (1 warning)\n",
                "  ! Rust service \"search\" has no Cargo.lock\n",
                "\n",
                "Git (1 warning)\n",
                "  ! you have uncommitted changes\n",
                "\n",
                "✗ deploy check (production) failed: 2 errors, 3 warnings\n",
            )
        );

        // JSON findings follow the same errors-first area order and include `area`.
        let val = serde_json::to_value(&report).unwrap();
        let areas: Vec<&str> = val["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["area"].as_str().unwrap())
            .collect();
        assert_eq!(
            areas,
            vec!["parsing", "secrets", "secrets", "dependencies", "git"]
        );
        assert_eq!(val["findings"][1]["severity"], "error");
        assert_eq!(val["findings"][2]["severity"], "warning");
    }

    #[test]
    fn renders_validated_paths_and_aligned_variables_only_when_present() {
        let mut report = Report::new();
        report
            .infra_configs
            .insert("core".into(), "infra.core.json".into());
        report
            .infra_configs
            .insert("web".into(), "infra.web.json".into());
        report.infra_variables.insert(
            "core".into(),
            BTreeMap::from([
                ("DB_HOST".into(), "string"),
                ("DB_PASSWORD".into(), "secret"),
            ]),
        );
        report.infra_variables.insert("web".into(), BTreeMap::new());
        assert_eq!(
            render_report(&report, "build check", false),
            concat!(
                "✓ Validated infra config infra.core.json for image \"core\"\n",
                "Runtime environment variables\n",
                "  DB_HOST      string\n",
                "  DB_PASSWORD  secret\n\n",
                "✓ Validated infra config infra.web.json for image \"web\"\n\n",
                "✓ build check passed\n",
            )
        );
    }

    #[test]
    fn renders_passing_report() {
        let report = Report::new();
        assert_eq!(
            render_report(&report, "build check", false),
            "✓ build check passed\n"
        );
    }
}
