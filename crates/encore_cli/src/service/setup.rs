//! What `encore service new` does once a template's files are written: point
//! the service at the Encore SDK that matches this CLI, install its
//! dependencies, and say what the service adds to the app — the infrastructure
//! it declares and the secrets it needs.
//!
//! # The SDK version
//!
//! A template doesn't pin an SDK version: it writes `{{sdk_version}}` where
//! one goes (`"@encore.dev/sdk": "{{sdk_version}}"`, `"encore-dev=={{sdk_version}}"`,
//! `encore-dev = "={{sdk_version}}"`). The SDK has to match the CLI, whose
//! runtime it loads, so the placeholder is this CLI's own release version,
//! which every SDK package is published at. It is spelled for the file it is
//! in: PEP 440 (`2.0.0a9`) in Python manifests, SemVer (`2.0.0-alpha.9`)
//! elsewhere. A Go template requires the SDK at `v2.0.0`, a placeholder, and
//! ships no `go.sum`: its module is moved to this CLI's SDK and tidied (see
//! [`complete_go_module`]).
//!
//! A CLI built in an Encore checkout has no published SDK of its version, so
//! once the files are written the dependency is pointed at the checkout's SDK
//! with the package manager's own command (`bun add @encore.dev/sdk@file:…`).
//!
//! # What it adds
//!
//! Read from the app's parse, not from the template: the app is parsed before
//! the files are written and after, and what is new is what the service adds.

use std::path::{Path, PathBuf};

use console::style;
use encore_lib::metapb;
use serde::Serialize;

use crate::version::{RELEASE_CHANNEL, RELEASE_TAG, ReleaseChannel};

/// The placeholder a template writes where the SDK's version goes.
pub const SDK_VERSION: &str = "{{sdk_version}}";

/// The Encore SDK a new service depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sdk {
    /// This CLI's version, as SemVer without the `v`: `2.0.0-alpha.9`.
    pub version: String,
    pub source: SdkSource,
}

/// Where the SDK packages of [`Sdk::version`] come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SdkSource {
    /// The registries (npm, PyPI, crates.io), where it was released with this
    /// CLI.
    Released,
    /// The Encore source checkout this CLI was built in.
    Checkout(PathBuf),
    /// Nowhere: a development build outside a checkout.
    Unreleased,
}

impl Sdk {
    /// The SDK that matches this CLI.
    pub fn current() -> Sdk {
        let version = RELEASE_TAG.trim_start_matches('v').to_owned();
        let source = if *RELEASE_CHANNEL != ReleaseChannel::Dev {
            SdkSource::Released
        } else {
            match encore_lib::toolchain::source_checkout() {
                Some(root) => SdkSource::Checkout(root),
                None => SdkSource::Unreleased,
            }
        };
        Sdk { version, source }
    }

    /// What [`SDK_VERSION`] stands for in the template file at `path`.
    pub fn version_in(&self, path: &str) -> String {
        if is_python_manifest(path) {
            pep440(&self.version).unwrap_or_else(|| self.version.clone())
        } else {
            self.version.clone()
        }
    }
}

/// Whether the file at `path` lists Python requirements, whose versions are
/// spelled per PEP 440.
fn is_python_manifest(path: &str) -> bool {
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    name == "pyproject.toml" || (name.starts_with("requirements") && name.ends_with(".txt"))
}

/// A release version as PyPI has it: `2.0.0-alpha.9` is `2.0.0a9`. The same
/// mapping the release uses (`xtask/src/python.rs`); `None` for one it has no
/// spelling for.
pub(crate) fn pep440(version: &str) -> Option<String> {
    let (base, pre) = match version.split_once('-') {
        Some((base, pre)) => (base, Some(pre)),
        None => (version, None),
    };
    let parts: Vec<&str> = base.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let Some(pre) = pre else {
        return Some(base.to_owned());
    };
    let (channel, number) = pre.split_once('.')?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let suffix = match channel {
        "alpha" => "a",
        "beta" => "b",
        "dev" | "nightly" => ".dev",
        _ => return None,
    };
    Some(format!("{base}{suffix}{number}"))
}

// --- installing -------------------------------------------------------------

/// The package manager that installs a service's dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageManager {
    Bun,
    Npm,
    Pnpm,
    Yarn,
    Uv,
    Cargo,
}

impl PackageManager {
    /// The package manager of the service in `dir`, or `None` for one with
    /// nothing to install (Go, or no manifest).
    ///
    /// For JavaScript, `package.json`'s `packageManager` field decides, then
    /// the program `encore.service.json` runs the service with (`bun run
    /// start`), then a lockfile; npm otherwise. Python is installed with uv,
    /// Rust with cargo.
    pub fn detect(dir: &Path) -> Option<PackageManager> {
        if dir.join("package.json").is_file() {
            return Some(
                package_json_manager(dir)
                    .or_else(|| run_program(dir).and_then(|p| js_manager(&p)))
                    .or_else(|| lockfile_manager(dir))
                    .unwrap_or(PackageManager::Npm),
            );
        }
        if dir.join("pyproject.toml").is_file() {
            return Some(PackageManager::Uv);
        }
        if dir.join("Cargo.toml").is_file() {
            return Some(PackageManager::Cargo);
        }
        None
    }

    pub fn program(self) -> &'static str {
        match self {
            PackageManager::Bun => "bun",
            PackageManager::Npm => "npm",
            PackageManager::Pnpm => "pnpm",
            PackageManager::Yarn => "yarn",
            PackageManager::Uv => "uv",
            PackageManager::Cargo => "cargo",
        }
    }

    /// What installing with it is called while it runs.
    pub fn installing(self) -> &'static str {
        match self {
            PackageManager::Bun => "Installing dependencies with bun",
            PackageManager::Npm => "Installing dependencies with npm",
            PackageManager::Pnpm => "Installing dependencies with pnpm",
            PackageManager::Yarn => "Installing dependencies with yarn",
            PackageManager::Uv => "Installing dependencies with uv",
            PackageManager::Cargo => "Fetching dependencies with cargo",
        }
    }

    /// The command that installs the dependencies the manifest lists.
    pub fn install(self) -> Vec<String> {
        let args: &[&str] = match self {
            PackageManager::Uv => &["sync"],
            // Resolves and downloads, and writes Cargo.lock; the build is
            // left to `encore run`.
            PackageManager::Cargo => &["fetch"],
            _ => &["install"],
        };
        self.command(args.iter().map(|a| a.to_string()))
    }

    /// The SDK's package name in this ecosystem.
    fn sdk_package(self) -> &'static str {
        match self {
            PackageManager::Uv | PackageManager::Cargo => "encore-dev",
            _ => "@encore.dev/sdk",
        }
    }

    /// The command that makes the SDK the one in the checkout at `root`.
    fn use_checkout_sdk(self, root: &Path) -> Vec<String> {
        let path = |rel: &str| {
            crate::sdk_deps::SdkTarget::in_checkout(root, rel)
                .to_string_lossy()
                .into_owned()
        };
        let js = || format!("@encore.dev/sdk@file:{}", path("sdk/ts/infra"));
        let args = match self {
            PackageManager::Bun | PackageManager::Pnpm | PackageManager::Yarn => {
                vec!["add".to_owned(), js()]
            }
            PackageManager::Npm => vec!["install".to_owned(), js()],
            PackageManager::Uv => vec![
                "add".to_owned(),
                "--editable".to_owned(),
                path("sdk/py/infra"),
            ],
            PackageManager::Cargo => vec![
                "add".to_owned(),
                "encore-dev".to_owned(),
                "--path".to_owned(),
                path("sdk/rs/encore"),
            ],
        };
        self.command(args)
    }

    fn command(self, args: impl IntoIterator<Item = String>) -> Vec<String> {
        std::iter::once(self.program().to_owned())
            .chain(args)
            .collect()
    }

    /// The manifest naming the dependencies.
    fn manifest(self) -> &'static str {
        match self {
            PackageManager::Uv => "pyproject.toml",
            PackageManager::Cargo => "Cargo.toml",
            _ => "package.json",
        }
    }
}

/// `package.json`'s `packageManager` field (`bun@1.3.4`), as corepack reads it.
fn package_json_manager(dir: &Path) -> Option<PackageManager> {
    let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let field = json.get("packageManager")?.as_str()?;
    js_manager(field.split('@').next()?)
}

/// The program `encore.service.json`'s `dev.cmd` starts, without its
/// directory, else Bun when its `runtime` is (Node says nothing of the
/// package manager).
fn run_program(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("encore.service.json")).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let Some(program) = json.pointer("/dev/cmd/0").and_then(|p| p.as_str()) else {
        let runtime = json.get("runtime")?.as_str()?;
        return (runtime == "bun").then(|| runtime.to_string());
    };
    Some(
        Path::new(program)
            .file_name()?
            .to_string_lossy()
            .into_owned(),
    )
}

fn js_manager(program: &str) -> Option<PackageManager> {
    Some(match program {
        "bun" | "bunx" => PackageManager::Bun,
        "npm" | "npx" | "node" => PackageManager::Npm,
        "pnpm" => PackageManager::Pnpm,
        "yarn" => PackageManager::Yarn,
        _ => return None,
    })
}

fn lockfile_manager(dir: &Path) -> Option<PackageManager> {
    [
        ("bun.lock", PackageManager::Bun),
        ("bun.lockb", PackageManager::Bun),
        ("pnpm-lock.yaml", PackageManager::Pnpm),
        ("yarn.lock", PackageManager::Yarn),
        ("package-lock.json", PackageManager::Npm),
    ]
    .into_iter()
    .find(|(file, _)| dir.join(file).is_file())
    .map(|(_, pm)| pm)
}

/// How installing a service's dependencies went.
#[derive(Debug, Clone, Serialize)]
pub struct Installed {
    pub manager: PackageManager,
    /// The commands run, or to run, as typed in a shell, in the service's
    /// directory.
    pub commands: Vec<String>,
    /// Whether they were run (not with `--no-install`).
    pub ran: bool,
    /// Why they failed, when they did: the command and its last lines of
    /// output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The commands that set up the dependencies of the service in `dir`, with
/// the package manager running them; `None` when there is nothing to install.
pub fn plan(dir: &Path, sdk: &Sdk) -> Option<(PackageManager, Vec<Vec<String>>)> {
    let manager = PackageManager::detect(dir)?;
    let mut commands = Vec::new();
    if let SdkSource::Checkout(root) = &sdk.source {
        let manifest = std::fs::read_to_string(dir.join(manager.manifest())).unwrap_or_default();
        if manifest.contains(manager.sdk_package()) {
            commands.push(manager.use_checkout_sdk(root));
        }
    }
    commands.push(manager.install());
    Some((manager, commands))
}

/// Sets up the dependencies of the service in `dir`, or with `run` false only
/// says how. Stops at the first command that fails.
pub async fn install(dir: &Path, sdk: &Sdk, run: bool) -> Option<Installed> {
    let (manager, commands) = plan(dir, sdk)?;
    let mut installed = Installed {
        manager,
        commands: commands.iter().map(|c| shell_words(c)).collect(),
        ran: run,
        error: None,
    };
    if !run {
        return Some(installed);
    }
    for command in &commands {
        if let Err(error) = run_command(dir, command).await {
            installed.error = Some(error);
            break;
        }
    }
    Some(installed)
}

/// How many lines of a failed command's output are kept.
const ERROR_LINES: usize = 15;

async fn run_command(dir: &Path, command: &[String]) -> Result<(), String> {
    let shown = shell_words(command);
    let output = tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => {
                format!("`{shown}` could not run: {} is not installed", command[0])
            }
            _ => format!("`{shown}` could not run: {err}"),
        })?;
    if output.status.success() {
        return Ok(());
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = lines[lines.len().saturating_sub(ERROR_LINES)..].join("\n");
    let status = match output.status.code() {
        Some(code) => format!("exit code {code}"),
        None => "a signal".to_owned(),
    };
    Err(format!("`{shown}` failed ({status}):\n{tail}"))
}

/// `command` as it would be typed in a shell: arguments with spaces or quotes
/// single-quoted.
fn shell_words(command: &[String]) -> String {
    command
        .iter()
        .map(|arg| {
            if !arg.is_empty()
                && arg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./:@=+,".contains(c))
            {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// --- the Go module ----------------------------------------------------------

/// What `encore service new` shows while it completes a Go module.
pub const COMPLETING_GO_MODULE: &str = "Completing the Go module";

/// How completing a Go service's module went (see [`complete_go_module`]).
#[derive(Debug, Clone, Serialize)]
pub struct GoModule {
    /// Whether it was completed (not with `--no-install`).
    pub ran: bool,
    /// Why it could not be, when it could not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Puts the Go module of the service in `dir`, in the app at `app_root`, on
/// this CLI's SDK, with every requirement and `go.sum` line its imports need,
/// as `encore app new` does (see `sdk_deps::complete_go_module`): a template
/// requires a placeholder version of the SDK and ships no `go.sum`. Only done
/// when `run` (not with `--no-install`); `None` for a service without a
/// `go.mod`.
pub async fn complete_go_module(dir: &Path, app_root: &Path, run: bool) -> Option<GoModule> {
    complete_go_module_with(dir, app_root, run, |dir, app_root| {
        crate::sdk_deps::complete_go_module(dir, app_root)
            .map(drop)
            .map_err(|err| err.to_string())
    })
    .await
}

/// [`complete_go_module`], completing the module with `complete`.
async fn complete_go_module_with<F>(
    dir: &Path,
    app_root: &Path,
    run: bool,
    complete: F,
) -> Option<GoModule>
where
    F: FnOnce(&Path, &Path) -> Result<(), String> + Send + 'static,
{
    if !dir.join("go.mod").is_file() {
        return None;
    }
    let mut module = GoModule {
        ran: run,
        error: None,
    };
    if !run {
        return Some(module);
    }
    // It runs the go command, which needs the module proxy and the checksum
    // database.
    let (dir, app_root) = (dir.to_path_buf(), app_root.to_path_buf());
    module.error = match tokio::task::spawn_blocking(move || complete(&dir, &app_root)).await {
        Ok(result) => result.err(),
        Err(err) => Some(err.to_string()),
    };
    Some(module)
}

// --- what it adds -----------------------------------------------------------

/// What a new service adds to the app, as the parse after it was written has
/// it and the one before did not.
#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub struct Added {
    /// Its APIs and the infrastructure it declares.
    pub resources: Vec<Resource>,
    /// The secrets it declares.
    pub secrets: Vec<NeededSecret>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Resource {
    /// What it is: "Postgres database", "Pub/Sub topic", ...
    pub kind: &'static str,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NeededSecret {
    pub name: String,
    /// The service whose own secret it is; `None` for an app-wide one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Its doc comment: what it is and where to get a value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// Whether this machine or Encore Cloud already has a value for it.
    pub set: bool,
    /// Whether the secret is declared optional.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
    /// The command that sets it.
    pub command: String,
}

/// What `after` has that `before` did not, for the new service `service`.
/// `has_value` says whether a secret (its name, and its service for a
/// service's own) already has a value.
pub fn added(
    before: &metapb::Resources,
    after: &metapb::Resources,
    service: &str,
    has_value: impl Fn(&str, Option<&str>) -> bool,
) -> Added {
    let mut resources = Vec::new();
    if let Some(svc) = after.services.get(service) {
        resources.extend(svc.api_specs.iter().filter_map(api).map(|detail| Resource {
            kind: "API",
            name: detail,
            detail: None,
        }));
    }

    // Sorted, since the maps are.
    fn new_keys<'a, V>(
        before: &std::collections::BTreeMap<String, V>,
        after: &'a std::collections::BTreeMap<String, V>,
    ) -> Vec<(&'a String, &'a V)> {
        after
            .iter()
            .filter(|(key, _)| !before.contains_key(*key))
            .collect()
    }

    for (_, db) in new_keys(&before.sql_databases, &after.sql_databases) {
        let migrations = db.def.as_ref().map(|d| d.migrations.len()).unwrap_or(0);
        resources.push(Resource {
            kind: "Postgres database",
            name: db.name.clone(),
            detail: match migrations {
                0 => None,
                1 => Some("1 migration".to_owned()),
                n => Some(format!("{n} migrations")),
            },
        });
    }
    for (_, db) in new_keys(&before.clickhouse_databases, &after.clickhouse_databases) {
        let migrations = db.def.as_ref().map(|d| d.migrations.len()).unwrap_or(0);
        resources.push(Resource {
            kind: "ClickHouse database",
            name: db.name.clone(),
            detail: match migrations {
                0 => None,
                1 => Some("1 migration".to_owned()),
                n => Some(format!("{n} migrations")),
            },
        });
    }
    for (_, topic) in new_keys(&before.pubsub_topics, &after.pubsub_topics) {
        resources.push(Resource {
            kind: "Pub/Sub topic",
            name: topic.name.clone(),
            detail: None,
        });
    }
    for (_, sub) in new_keys(&before.pubsub_subscriptions, &after.pubsub_subscriptions) {
        resources.push(Resource {
            kind: "Pub/Sub subscription",
            name: sub.name.clone(),
            detail: Some(format!("to {}", sub.topic)),
        });
    }
    for (_, bucket) in new_keys(&before.buckets, &after.buckets) {
        let flags: Vec<&str> = [(bucket.public, "public"), (bucket.versioned, "versioned")]
            .into_iter()
            .filter_map(|(on, word)| on.then_some(word))
            .collect();
        resources.push(Resource {
            kind: "Object storage bucket",
            name: bucket.name.clone(),
            detail: (!flags.is_empty()).then(|| flags.join(", ")),
        });
    }
    for (_, job) in new_keys(&before.cron_jobs, &after.cron_jobs) {
        resources.push(Resource {
            kind: "Cron job",
            name: job.name.clone(),
            detail: job.def.as_ref().and_then(|d| schedule(&d.schedule)),
        });
    }
    for (_, redis) in new_keys(&before.redis_databases, &after.redis_databases) {
        resources.push(Resource {
            kind: "Redis database",
            name: redis.name.clone(),
            detail: None,
        });
    }
    for (_, gateway) in new_keys(&before.gateways, &after.gateways) {
        resources.push(Resource {
            kind: "Gateway",
            name: gateway.name.clone(),
            detail: None,
        });
    }
    for (_, frontend) in new_keys(&before.frontends, &after.frontends) {
        resources.push(Resource {
            kind: "Frontend",
            name: frontend.name.clone(),
            detail: None,
        });
    }
    for (_, config) in new_keys(&before.configs, &after.configs) {
        resources.push(Resource {
            kind: "Config",
            name: config.name.clone(),
            detail: None,
        });
    }

    let secrets = new_keys(&before.secrets, &after.secrets)
        .into_iter()
        .map(|(_, secret)| {
            use metapb::secret::Scope;
            let owner = match &secret.scope {
                Some(Scope::Local(scope)) => Some(scope.service.clone()),
                _ => None,
            };
            let command = match &owner {
                Some(owner) => format!("encore secret set {owner}.{}", secret.name),
                None => format!("encore secret set {}", secret.name),
            };
            NeededSecret {
                set: has_value(&secret.name, owner.as_deref()),
                optional: secret.optional,
                doc: secret
                    .def
                    .as_ref()
                    .and_then(|d| d.doc.as_deref())
                    .and_then(doc_sentence),
                name: secret.name.clone(),
                service: owner,
                command,
            }
        })
        .collect();

    Added { resources, secrets }
}

/// A cron job's schedule as the parser encodes it (`every:<minutes>`,
/// `schedule:<expr>`), for reading.
fn schedule(encoded: &str) -> Option<String> {
    if let Some(minutes) = encoded.strip_prefix("every:") {
        return Some(match minutes.parse::<u64>() {
            Ok(1) => "every minute".to_owned(),
            Ok(m) if m % (24 * 60) == 0 && m / (24 * 60) == 1 => "every day".to_owned(),
            Ok(m) if m % 60 == 0 && m / 60 == 1 => "every hour".to_owned(),
            Ok(m) if m % (24 * 60) == 0 => format!("every {} days", m / (24 * 60)),
            Ok(m) if m % 60 == 0 => format!("every {} hours", m / 60),
            _ => format!("every {minutes} minutes"),
        });
    }
    let expr = encoded.strip_prefix("schedule:").unwrap_or(encoded);
    (!expr.is_empty()).then(|| expr.to_owned())
}

/// A doc comment as one sentence-led paragraph: whitespace collapsed, and a Go
/// comment's leading name dropped (`slackWebhookURL is the webhook` is "The
/// webhook").
fn doc_sentence(doc: &str) -> Option<String> {
    let doc = doc.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut words = doc.splitn(3, ' ');
    let (first, verb, rest) = (words.next()?, words.next(), words.next());
    let named = first.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && first.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && first.chars().any(|c| c.is_ascii_uppercase());
    let doc = match (named, verb, rest) {
        (true, Some("is" | "are" | "holds"), Some(rest)) => {
            let mut chars = rest.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().chain(chars).collect(),
                None => doc,
            }
        }
        _ => doc,
    };
    (!doc.is_empty()).then_some(doc)
}

/// An API as `encore service list` describes it.
fn api(spec: &encore_lib::apipb::ApiSpec) -> Option<String> {
    super::describe_api(spec)
}

// --- rendering --------------------------------------------------------------

/// How wide [`render`] wraps secrets' docs.
const WRAP_AT: usize = 88;

/// The setup as text for the terminal or an agent: the install, what the
/// service adds, and the secrets to set. `dir` is the service's directory as
/// shown to the reader; `problem` is why the app could not be parsed after.
pub fn render(
    installed: Option<&Installed>,
    go_module: Option<&GoModule>,
    added: Option<&Added>,
    problem: Option<&str>,
    dir: &Path,
) -> String {
    let mut out = String::new();

    // Not completed with `--no-install`, the module is left for Encore's
    // build, which moves it to its SDK too: nothing to do before running.
    if let Some(GoModule { ran: true, error }) = go_module {
        match error {
            None => out.push_str(&format!(
                "\n{} Completed the Go module: go.mod and go.sum on this Encore's SDK\n",
                style(crate::term::TICK).green(),
            )),
            Some(error) => out.push_str(&format!(
                "\n{} Could not complete the Go module. {error}\nEncore moves it to its SDK \
                 when it builds the service; until then, `go` commands in {} may fail.\n",
                style("!").yellow().bold(),
                dir.display()
            )),
        }
    }

    if let Some(installed) = installed {
        let commands = installed.commands.join(" && ");
        match (&installed.error, installed.ran) {
            (None, true) => out.push_str(&format!(
                "\n{} Installed dependencies: {}\n",
                style(crate::term::TICK).green(),
                style(&commands).dim()
            )),
            (None, false) => out.push_str(&format!(
                "\nInstall dependencies in {} before running:\n    {commands}\n",
                dir.display()
            )),
            (Some(error), _) => {
                out.push_str(&format!(
                    "\n{} Could not install dependencies. {error}\n",
                    style("!").yellow().bold()
                ));
                out.push_str(&format!(
                    "After fixing the issue, run in {}:\n    {commands}\n",
                    dir.display()
                ));
            }
        }
    }

    if let Some(problem) = problem {
        out.push_str(&format!(
            "\n{} The app failed to parse after adding the service:\n",
            style("!").yellow().bold()
        ));
        for line in problem.lines() {
            out.push_str(&format!("    {line}\n"));
        }
    }

    let Some(added) = added else {
        return out;
    };
    if !added.resources.is_empty() {
        out.push_str(&format!("\n{}\n", style("Adds").bold()));
        let width = added
            .resources
            .iter()
            .map(|r| r.kind.chars().count())
            .max()
            .unwrap_or(0);
        for r in &added.resources {
            let detail = r
                .detail
                .as_deref()
                .map(|d| format!("  {}", style(format!("({d})")).dim()))
                .unwrap_or_default();
            out.push_str(&format!(
                "  {:<width$}  {}{detail}\n",
                r.kind,
                r.name,
                width = width
            ));
        }
    }

    let (unset, set): (Vec<_>, Vec<_>) = added.secrets.iter().partition(|s| !s.set);
    if !unset.is_empty() {
        out.push_str(&format!(
            "\n{} ({}), each read from stdin:\n",
            style("Secrets to set").bold(),
            unset.len()
        ));
        for secret in &unset {
            if secret.optional {
                out.push_str(&format!(
                    "  {} {}\n",
                    style(&secret.name).bold(),
                    style("(optional)").dim()
                ));
            } else {
                out.push_str(&format!("  {}\n", style(&secret.name).bold()));
            }
            if let Some(doc) = &secret.doc {
                push_wrapped(&mut out, doc, 6);
            }
            out.push_str(&format!("      {}\n", style(&secret.command).cyan()));
        }
    }
    if !set.is_empty() {
        let names: Vec<&str> = set.iter().map(|s| s.name.as_str()).collect();
        out.push_str(&format!("\nSecrets already set: {}\n", names.join(", ")));
    }
    out
}

/// Appends `text`, word-wrapped at [`WRAP_AT`] and indented by `indent`.
fn push_wrapped(out: &mut String, text: &str, indent: usize) {
    let room = WRAP_AT.saturating_sub(indent).max(40);
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > room {
            out.push_str(&format!("{:indent$}{line}\n", ""));
            line.clear();
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(word);
    }
    if !line.is_empty() {
        out.push_str(&format!("{:indent$}{line}\n", ""));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spells_the_version_for_the_file() {
        let sdk = Sdk {
            version: "2.0.0-alpha.9".into(),
            source: SdkSource::Released,
        };
        assert_eq!(sdk.version_in("package.json"), "2.0.0-alpha.9");
        assert_eq!(sdk.version_in("Cargo.toml"), "2.0.0-alpha.9");
        assert_eq!(sdk.version_in("pyproject.toml"), "2.0.0a9");
        assert_eq!(sdk.version_in("sub/requirements-dev.txt"), "2.0.0a9");

        assert_eq!(pep440("2.0.0").as_deref(), Some("2.0.0"));
        assert_eq!(pep440("2.0.0-beta.2").as_deref(), Some("2.0.0b2"));
        assert_eq!(
            pep440("2.0.0-nightly.20260921").as_deref(),
            Some("2.0.0.dev20260921")
        );
        // No PEP 440 spelling: written as it is.
        assert_eq!(pep440("0.1.0-dev"), None);
        let dev = Sdk {
            version: "0.1.0-dev".into(),
            source: SdkSource::Unreleased,
        };
        assert_eq!(dev.version_in("pyproject.toml"), "0.1.0-dev");
    }

    fn write(dir: &Path, files: &[(&str, &str)]) {
        for (path, contents) in files {
            std::fs::write(dir.join(path), contents).unwrap();
        }
    }

    #[test]
    fn detects_the_package_manager() {
        let detect = |files: &[(&str, &str)]| {
            let tmp = tempfile::tempdir().unwrap();
            write(tmp.path(), files);
            PackageManager::detect(tmp.path())
        };
        let bun_run = r#"{"dev": {"cmd": ["bun", "run", "start"]}}"#;
        assert_eq!(
            detect(&[("package.json", "{}"), ("encore.service.json", bun_run)]),
            Some(PackageManager::Bun)
        );
        assert_eq!(
            detect(&[
                ("package.json", r#"{"packageManager": "pnpm@9.1.0"}"#),
                ("encore.service.json", bun_run)
            ]),
            Some(PackageManager::Pnpm)
        );
        assert_eq!(
            detect(&[("package.json", "{}"), ("yarn.lock", "")]),
            Some(PackageManager::Yarn)
        );
        assert_eq!(detect(&[("package.json", "{}")]), Some(PackageManager::Npm));
        assert_eq!(detect(&[("pyproject.toml", "")]), Some(PackageManager::Uv));
        assert_eq!(detect(&[("Cargo.toml", "")]), Some(PackageManager::Cargo));
        assert_eq!(detect(&[("go.mod", "")]), None);
    }

    #[test]
    fn points_a_checkout_build_at_the_checkout_sdk() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            &[(
                "pyproject.toml",
                "dependencies = [\"encore-dev==0.1.0-dev\"]",
            )],
        );
        let released = Sdk {
            version: "2.0.0-alpha.9".into(),
            source: SdkSource::Released,
        };
        assert_eq!(
            plan(tmp.path(), &released),
            Some((PackageManager::Uv, vec![vec!["uv".into(), "sync".into()]]))
        );

        let checkout = Sdk {
            version: "0.1.0-dev".into(),
            source: SdkSource::Checkout(PathBuf::from("/src/encore")),
        };
        let (_, commands) = plan(tmp.path(), &checkout).unwrap();
        // Spelled as the platform does: `\src\encore\sdk\py\infra` on Windows.
        let sdk = Path::new("/src/encore")
            .join("sdk")
            .join("py")
            .join("infra");
        assert_eq!(
            commands,
            vec![
                vec![
                    "uv".to_owned(),
                    "add".to_owned(),
                    "--editable".to_owned(),
                    sdk.to_string_lossy().into_owned()
                ],
                vec!["uv".to_owned(), "sync".to_owned()]
            ]
        );

        // A service that doesn't use the SDK is only installed.
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), &[("package.json", "{}")]);
        let (_, commands) = plan(tmp.path(), &checkout).unwrap();
        assert_eq!(commands, vec![vec!["npm".to_owned(), "install".to_owned()]]);
    }

    #[test]
    fn reads_schedules_and_docs() {
        assert_eq!(schedule("every:60").as_deref(), Some("every hour"));
        assert_eq!(schedule("every:120").as_deref(), Some("every 2 hours"));
        assert_eq!(schedule("every:1440").as_deref(), Some("every day"));
        assert_eq!(schedule("every:15").as_deref(), Some("every 15 minutes"));
        assert_eq!(schedule("schedule:0 3 * * *").as_deref(), Some("0 3 * * *"));
        assert_eq!(schedule(""), None);

        assert_eq!(
            doc_sentence("slackWebhookURL is the Slack\n webhook.").as_deref(),
            Some("The Slack webhook.")
        );
        // Only a Go-style name is dropped, not a sentence's first word.
        assert_eq!(
            doc_sentence("Your Sentry project's DSN.").as_deref(),
            Some("Your Sentry project's DSN.")
        );
        assert_eq!(
            doc_sentence("signing is required").as_deref(),
            Some("signing is required")
        );
        assert_eq!(doc_sentence("  "), None);
    }

    #[test]
    fn quotes_what_a_shell_would_split() {
        assert_eq!(
            shell_words(&[
                "bun".into(),
                "add".into(),
                "@encore.dev/sdk@file:/a b".into()
            ]),
            "bun add '@encore.dev/sdk@file:/a b'"
        );
    }

    #[test]
    fn lists_what_the_service_adds() {
        use metapb::secret::{Scope, ServiceScope};
        let mut before = metapb::Resources::default();
        before.sql_databases.insert(
            "users".into(),
            metapb::SqlDatabase {
                name: "users".into(),
                ..Default::default()
            },
        );
        before.secrets.insert(
            "Shared".into(),
            metapb::Secret {
                name: "Shared".into(),
                ..Default::default()
            },
        );
        let mut after = before.clone();
        after.sql_databases.insert(
            "billing".into(),
            metapb::SqlDatabase {
                name: "billing".into(),
                def: Some(metapb::SqlDatabaseDef {
                    migrations: vec![Default::default(), Default::default()],
                    ..Default::default()
                }),
            },
        );
        after.cron_jobs.insert(
            "nightly-report".into(),
            metapb::CronJob {
                name: "nightly-report".into(),
                def: Some(metapb::CronJobDef {
                    schedule: "0 3 * * *".into(),
                    ..Default::default()
                }),
            },
        );
        for (key, name, doc) in [
            (
                "billing.ApiKey",
                "ApiKey",
                Some("The key,\n  from the dashboard."),
            ),
            ("billing.Signing", "Signing", None),
        ] {
            after.secrets.insert(
                key.into(),
                metapb::Secret {
                    name: name.into(),
                    def: Some(metapb::SecretDef {
                        doc: doc.map(Into::into),
                        ..Default::default()
                    }),
                    scope: Some(Scope::Local(ServiceScope {
                        service: "billing".into(),
                    })),
                    ..Default::default()
                },
            );
        }

        let added = added(&before, &after, "billing", |name, service| {
            name == "Signing" && service == Some("billing")
        });
        assert_eq!(
            added
                .resources
                .iter()
                .map(|r| (r.kind, r.name.as_str(), r.detail.as_deref()))
                .collect::<Vec<_>>(),
            vec![
                ("Postgres database", "billing", Some("2 migrations")),
                ("Cron job", "nightly-report", Some("0 3 * * *")),
            ]
        );
        assert_eq!(
            added.secrets,
            vec![
                NeededSecret {
                    name: "ApiKey".into(),
                    service: Some("billing".into()),
                    doc: Some("The key, from the dashboard.".into()),
                    set: false,
                    optional: false,
                    command: "encore secret set billing.ApiKey".into(),
                },
                NeededSecret {
                    name: "Signing".into(),
                    service: Some("billing".into()),
                    doc: None,
                    set: true,
                    optional: false,
                    command: "encore secret set billing.Signing".into(),
                },
            ]
        );

        let text = console::strip_ansi_codes(&render(
            None,
            None,
            Some(&added),
            None,
            Path::new("billing"),
        ))
        .into_owned();
        assert!(
            text.contains("Postgres database  billing  (2 migrations)"),
            "{text}"
        );
        assert!(text.contains("Secrets to set (1)"), "{text}");
        assert!(
            text.contains("      The key, from the dashboard.\n"),
            "{text}"
        );
        assert!(text.contains("encore secret set billing.ApiKey"), "{text}");
        assert!(text.contains("Secrets already set: Signing"), "{text}");
    }

    /// A Go template's `go.mod`: the SDK at the placeholder version, no `go.sum`.
    const TEMPLATE_GO_MOD: &str =
        "module encore.app/greeter\n\ngo 1.27\n\nrequire sdk.encore.dev/v2 v2.0.0\n";

    fn not_run(_: &Path, _: &Path) -> Result<(), String> {
        panic!("the module was completed")
    }

    fn go_service(app: &Path) -> PathBuf {
        let dir = app.join("greeter");
        std::fs::create_dir(&dir).unwrap();
        write(
            &dir,
            &[("go.mod", TEMPLATE_GO_MOD), ("main.go", "package main\n")],
        );
        dir
    }

    #[tokio::test]
    async fn a_go_services_module_is_completed_unless_not_installing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = go_service(tmp.path());

        let skipped = complete_go_module_with(&dir, tmp.path(), false, not_run)
            .await
            .unwrap();
        assert!(!skipped.ran && skipped.error.is_none(), "{skipped:?}");
        assert_eq!(
            std::fs::read_to_string(dir.join("go.mod")).unwrap(),
            TEMPLATE_GO_MOD
        );
        assert!(!dir.join("go.sum").exists());
        // Encore's build moves it: nothing to tell.
        let text = render(None, Some(&skipped), None, None, Path::new("greeter"));
        assert!(text.is_empty(), "{text}");

        let app_root = tmp.path().to_path_buf();
        let service = dir.clone();
        let completed = complete_go_module_with(&dir, tmp.path(), true, move |dir, root| {
            assert_eq!((dir, root), (service.as_path(), app_root.as_path()));
            Ok(())
        })
        .await
        .unwrap();
        assert!(completed.ran && completed.error.is_none(), "{completed:?}");
        let text = console::strip_ansi_codes(&render(
            None,
            Some(&completed),
            None,
            None,
            Path::new("greeter"),
        ))
        .into_owned();
        assert!(text.contains("Completed the Go module"), "{text}");
        assert_eq!(
            serde_json::to_value(&completed).unwrap(),
            serde_json::json!({"ran": true})
        );
    }

    #[tokio::test]
    async fn a_go_module_that_cannot_be_completed_is_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = go_service(tmp.path());
        let failed = complete_go_module_with(&dir, tmp.path(), true, |_, _| {
            Err(
                "go: sdk.encore.dev/v2@v2.0.6: dial tcp: lookup proxy.golang.org: no such host"
                    .into(),
            )
        })
        .await
        .unwrap();
        assert!(failed.ran, "{failed:?}");
        let text = console::strip_ansi_codes(&render(
            None,
            Some(&failed),
            None,
            None,
            Path::new("greeter"),
        ))
        .into_owned();
        assert!(
            text.contains("! Could not complete the Go module. go: sdk.encore.dev/v2@v2.0.6"),
            "{text}"
        );
        assert!(text.contains("`go` commands in greeter may fail"), "{text}");
        assert_eq!(
            serde_json::to_value(&failed).unwrap()["error"],
            serde_json::json!(failed.error.unwrap())
        );
    }

    #[tokio::test]
    async fn a_service_without_a_go_mod_has_no_go_module() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), &[("package.json", "{}")]);
        assert!(
            complete_go_module_with(tmp.path(), tmp.path(), true, not_run)
                .await
                .is_none()
        );
    }
}
