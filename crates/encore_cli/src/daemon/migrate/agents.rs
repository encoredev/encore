//! Finding the coding agents a developer has, and starting one.
//!
//! The ACP registry lists the agents that speak ACP and how to start each
//! (an npm or PyPI package, or a per-platform binary). It does not say which
//! ones a developer has set up, so Encore keeps a short list of **signs**
//! that one is — its own CLI on `PATH`, or its config directory — looked for
//! in the migration's environment. The registry is read from the network at
//! most once a day, and from a copy bundled into the binary when that fails.
//! A developer can add agents of their own, or replace a registry one, in
//! their settings (`[migrate.agents.<id>]`).
//!
//! How an agent is started follows Zed's lead:
//! - **npm**: installed once per agent into the cache dir with npm, at most
//!   the version the registry names (it can name one npm does not hand out
//!   yet), and run with `node` — the environment's, or Encore's own (see
//!   [`node`](super::node)).
//! - **PyPI**: run with `uvx`, which has to be on `PATH`.
//! - **binary**: the developer's own install when its command is on `PATH`,
//!   run with the registry's arguments. Otherwise downloaded once per
//!   version, checked against the registry's sha256 or, when it gives none,
//!   the digest GitHub publishes for the release asset. One that can be
//!   checked against neither is not run: the developer installs it, or sets
//!   it up in their settings.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use sha2::Digest as _;

use super::node::Node;

/// Where the registry is published.
const REGISTRY_URL: &str = "https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json";

/// How long a downloaded registry is used before it is fetched again.
const REGISTRY_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// The registry as the binary was built with it.
const BUNDLED: &str = include_str!("registry.json");

#[derive(Clone, Debug, Deserialize)]
pub struct Registry {
    pub agents: Vec<Entry>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Entry {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub distribution: Distribution,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Distribution {
    /// An npm package (the registry calls it `npx`).
    pub npx: Option<Package>,
    /// A PyPI package, run with `uvx`.
    pub uvx: Option<Package>,
    /// Per platform: "darwin-aarch64", "linux-x86_64", …
    #[serde(default)]
    pub binary: BTreeMap<String, Binary>,
    /// A command of the developer's own, from their settings.
    #[serde(skip)]
    pub custom: Option<Custom>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Package {
    pub package: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Binary {
    pub archive: String,
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub sha256: Option<String>,
}

/// An agent of the developer's own: `[migrate.agents.<id>]` in their
/// settings.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Custom {
    /// What it is called. Defaults to its id.
    #[serde(default)]
    pub name: Option<String>,
    /// The program: a path, or a name looked up on `PATH`.
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// Signs that a registry agent is set up on this machine: its commands on
/// `PATH`.
const SIGNS: &[(&str, &[&str])] = &[
    ("claude-acp", &["claude"]),
    ("codex-acp", &["codex"]),
    ("gemini", &["gemini"]),
    ("github-copilot-cli", &["copilot"]),
    ("opencode", &["opencode"]),
    ("cursor", &["cursor-agent"]),
    ("goose", &["goose"]),
    ("qwen-code", &["qwen"]),
    ("amp-acp", &["amp"]),
    ("auggie", &["auggie"]),
    ("cline", &["cline"]),
    ("factory-droid", &["droid"]),
    ("kimi", &["kimi"]),
    ("mistral-vibe", &["vibe"]),
];

/// An agent, as a developer picking one is shown it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Agent {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// Whether it looks set up here: what was found, if anything.
    pub found: Option<String>,
    /// What starting it needs and is missing ("uv (`uvx`)", "a build for
    /// this platform"), if anything.
    pub missing: Option<String>,
}

/// What the agents are looked for in: a migration's environment.
#[derive(Clone, Debug, Default)]
pub struct Env {
    pub vars: BTreeMap<String, String>,
}

impl Env {
    pub fn from_environ(environ: &[String]) -> Self {
        Self {
            vars: environ
                .iter()
                .filter_map(|entry| entry.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    /// The daemon's own.
    pub fn daemon() -> Self {
        Self {
            vars: std::env::vars().collect(),
        }
    }

    /// This environment's `PATH`. Windows names variables in any case, and
    /// its own environment has it as `Path`.
    pub fn path(&self) -> Option<&str> {
        if cfg!(windows) {
            return self
                .vars
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
                .map(|(_, value)| value.as_str());
        }
        self.vars.get("PATH").map(String::as_str)
    }

    /// The command `name` on this environment's `PATH`. Only its absolute
    /// entries are searched: a relative one (`.`, `node_modules/.bin`)
    /// depends on a directory the daemon doesn't run in.
    pub fn which(&self, name: &str) -> Option<PathBuf> {
        let path = self.path()?;
        let absolute =
            std::env::join_paths(std::env::split_paths(path).filter(|dir| dir.is_absolute()))
                .ok()?;
        let cwd = std::env::temp_dir();
        which::which_in(name, Some(absolute), cwd).ok()
    }
}

/// The agents in the developer's settings for the app at `app_root`:
/// `[migrate.agents.<id>]`, user-wide or the checkout's.
pub fn custom_agents(app_root: &Path) -> Result<BTreeMap<String, Custom>, String> {
    use encore_lib::settings::SettingsResultExt as _;
    let settings = encore_lib::settings::ResolvedSettings::for_app(app_root)
        .map_err(|e| format!("read the settings: {e}"))?;
    Ok(settings
        .get::<BTreeMap<String, Custom>>("migrate.agents")
        .optional()
        .map_err(|e| format!("the settings' [migrate.agents]: {e}"))?
        .unwrap_or_default())
}

/// How many service sessions may run at once: `migrate.max_sessions` in the
/// settings. Unset, 0 or unreadable is the default.
pub fn max_sessions(app_root: &Path) -> usize {
    use encore_lib::settings::SettingsResultExt as _;
    encore_lib::settings::ResolvedSettings::for_app(app_root)
        .ok()
        .and_then(|settings| {
            settings
                .get::<usize>("migrate.max_sessions")
                .optional()
                .ok()?
        })
        .filter(|n| *n > 0)
        .unwrap_or(super::runner::MAX_SESSIONS)
}

/// The files agents keep their settings for a project in, as they write
/// them in the checkout (Claude Code's "always allow" goes to
/// `.claude/settings.local.json`): the defaults, unless the settings name
/// others (`[migrate] agent_files`, user-wide or the checkout's). Relative to
/// the app root.
pub fn agent_files(app_root: &Path) -> Vec<String> {
    use encore_lib::settings::SettingsResultExt as _;
    const DEFAULT: &[&str] = &[".claude/settings.local.json", ".gemini/settings.json"];
    let named = encore_lib::settings::ResolvedSettings::for_app(app_root)
        .ok()
        .and_then(|s| s.get::<Vec<String>>("migrate.agent_files").optional().ok())
        .flatten();
    named.unwrap_or_else(|| DEFAULT.iter().map(|f| f.to_string()).collect())
}

impl Registry {
    pub fn bundled() -> Self {
        serde_json::from_str(BUNDLED).expect("the bundled ACP registry parses")
    }

    /// The registry: as downloaded today, else downloaded now, else the last
    /// download, else the bundled one.
    pub async fn load() -> Self {
        let cached = cache_dir().map(|dir| dir.join("registry.json"));
        let fresh = cached.as_ref().is_some_and(|path| {
            std::fs::metadata(path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age < REGISTRY_TTL)
        });
        if !fresh {
            match download_registry().await {
                Ok(text) => {
                    if let Some(path) = &cached {
                        if let Some(dir) = path.parent() {
                            let _ = std::fs::create_dir_all(dir);
                        }
                        let _ = std::fs::write(path, &text);
                    }
                    if let Ok(registry) = serde_json::from_str(&text) {
                        return registry;
                    }
                }
                Err(err) => tracing::debug!("fetch the ACP registry: {err}"),
            }
        }
        cached
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(Self::bundled)
    }

    /// The registry with the developer's own agents in it: added, or in the
    /// place of the registry's with the same id.
    pub fn with_custom(&self, custom: BTreeMap<String, Custom>) -> Registry {
        let mut agents: Vec<Entry> = custom
            .into_iter()
            .map(|(id, custom)| Entry {
                name: custom.name.clone().unwrap_or_else(|| id.clone()),
                id,
                version: String::new(),
                description: format!("{} (from your settings)", custom.command),
                distribution: Distribution {
                    custom: Some(custom),
                    ..Default::default()
                },
            })
            .collect();
        agents.extend(
            self.agents
                .iter()
                .filter(|entry| !agents.iter().any(|own| own.id == entry.id))
                .cloned()
                .collect::<Vec<_>>(),
        );
        Registry { agents }
    }

    pub fn get(&self, id: &str) -> Option<&Entry> {
        self.agents.iter().find(|a| a.id == id)
    }

    /// Every agent, the ones found here first, then by name; `last_used`
    /// first of all if it is found.
    pub fn agents(&self, env: &Env, last_used: Option<&str>) -> Vec<Agent> {
        let mut agents: Vec<Agent> = self
            .agents
            .iter()
            .map(|entry| Agent {
                id: entry.id.clone(),
                name: entry.name.clone(),
                version: entry.version.clone(),
                description: entry.description.clone(),
                found: found(entry, env),
                missing: missing(entry, env),
            })
            .collect();
        agents.sort_by_key(|a| {
            (
                !(a.found.is_some() && Some(a.id.as_str()) == last_used),
                a.found.is_none(),
                a.name.to_lowercase(),
            )
        });
        agents
    }
}

async fn download_registry() -> Result<String, String> {
    let response = super::http()
        .get(REGISTRY_URL)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("{REGISTRY_URL}: {}", response.status()));
    }
    response.text().await.map_err(|e| e.to_string())
}

/// Where agents are installed, and the registry kept.
fn cache_dir() -> Option<PathBuf> {
    Some(encore_lib::paths::cache_dir()?.join("acp"))
}

/// What says the agent is set up here, if anything does.
fn found(entry: &Entry, env: &Env) -> Option<String> {
    if entry.distribution.custom.is_some() {
        return Some("your settings".to_string());
    }
    if let Some((command, path)) = installed(entry, env) {
        return Some(format!("`{command}` at {}", path.display()));
    }
    // Its command, not a folder of its in the home directory: one is left
    // behind by an earlier install, or made by another tool.
    let (_, commands) = SIGNS.iter().find(|(known, _)| *known == entry.id)?;
    commands.iter().find_map(|command| {
        env.which(command)
            .map(|path| format!("`{command}` at {}", path.display()))
    })
}

/// What starting the agent needs and this environment lacks. An npm agent
/// lacks nothing: Encore brings Node.js when the environment has none.
fn missing(entry: &Entry, env: &Env) -> Option<String> {
    let d = &entry.distribution;
    if d.custom.is_some() || d.npx.is_some() || installed(entry, env).is_some() {
        return None;
    }
    if let Some(binary) = d.binary.get(platform()) {
        return (!checkable(binary)).then(|| unchecked(entry));
    }
    if d.uvx.is_some() && env.which("uvx").is_some() {
        return None;
    }
    Some(match &d.uvx {
        Some(_) => "uv (`uvx`)".to_string(),
        None => format!("a build for {}", platform()),
    })
}

/// The command a binary agent runs as: the file name of the registry's
/// `cmd` for this platform ("cursor-agent" for "./dist-package/cursor-agent").
fn command_of(entry: &Entry) -> Option<&str> {
    let binary = entry.distribution.binary.get(platform())?;
    Path::new(&binary.cmd).file_name()?.to_str()
}

/// Where the developer's own install of an agent is, for one whose download
/// can't be checked and so is never run: its command on `PATH`. The
/// registry's archive holds that same command, so it starts the same way,
/// with the registry's arguments. An agent whose download can be checked
/// runs as downloaded, the version the registry pins.
fn installed<'a>(entry: &'a Entry, env: &Env) -> Option<(&'a str, PathBuf)> {
    let d = &entry.distribution;
    if d.custom.is_some() || d.npx.is_some() || d.uvx.is_some() {
        return None;
    }
    if checkable(d.binary.get(platform())?) {
        return None;
    }
    let command = command_of(entry)?;
    Some((command, env.which(command)?))
}

/// This machine, as the registry names platforms.
pub fn platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "darwin-aarch64",
        ("macos", _) => "darwin-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        ("linux", _) => "linux-x86_64",
        ("windows", "aarch64") => "windows-aarch64",
        _ => "windows-x86_64",
    }
}

/// How to start an agent: a command, its arguments, and what to set in the
/// environment on top of the migration's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launch {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl Entry {
    /// How to start the agent in `env`, installing it first if it is not
    /// yet.
    pub async fn launch(&self, env: &Env) -> Result<Launch, String> {
        let d = &self.distribution;
        if let Some(custom) = &d.custom {
            let program = match Path::new(&custom.command).is_absolute() {
                true => PathBuf::from(&custom.command),
                false => env.which(&custom.command).ok_or_else(|| {
                    format!(
                        "{}: there is no `{}` on PATH (from [migrate.agents.{}] in your settings)",
                        self.name, custom.command, self.id
                    )
                })?,
            };
            return Ok(Launch {
                program,
                args: custom.args.clone(),
                env: custom.env.clone(),
            });
        }
        if let Some(p) = &d.npx {
            let node = Node::find_or_install(env).await?;
            let script = self.install_npm(p, &node, env).await?;
            let mut args = vec![script.to_string_lossy().into_owned()];
            args.extend(p.args.iter().cloned());
            let mut vars = p.env.clone();
            // What the agent starts with `node` runs on this one.
            vars.insert("PATH".to_string(), node.path_with_node(env.path()));
            return Ok(Launch {
                program: node.node,
                args,
                env: vars,
            });
        }
        if let (Some(p), Some(uvx)) = (&d.uvx, env.which("uvx")) {
            let mut args = vec![p.package.clone()];
            args.extend(p.args.iter().cloned());
            return Ok(Launch {
                program: uvx,
                args,
                env: p.env.clone(),
            });
        }
        if let Some(binary) = d.binary.get(platform()) {
            if let Some((_, program)) = installed(self, env) {
                return Ok(Launch {
                    program,
                    args: binary.args.clone(),
                    env: binary.env.clone(),
                });
            }
            let dir = self.install_binary(binary).await?;
            let program = dir.join(binary.cmd.trim_start_matches("./"));
            if !program.exists() {
                return Err(format!(
                    "unpacked {} archive does not contain {}",
                    self.name, binary.cmd
                ));
            }
            return Ok(Launch {
                program,
                args: binary.args.clone(),
                env: binary.env.clone(),
            });
        }
        Err(format!(
            "{} can't be started here: it needs {}",
            self.name,
            missing(self, env).unwrap_or_else(|| "something this machine lacks".to_string())
        ))
    }

    /// Installs an npm agent into its own directory, if what is there is not
    /// what the registry names, and returns the script to run with `node`.
    async fn install_npm(
        &self,
        package: &Package,
        node: &Node,
        env: &Env,
    ) -> Result<PathBuf, String> {
        let dir = cache_dir()
            .ok_or("could not determine a cache directory to install the agent")?
            .join("agents")
            .join(sanitize(&self.id))
            .join("npm");
        std::fs::create_dir_all(&dir).map_err(|e| format!("install {}: {e}", self.name))?;
        let (name, spec) = bounded_npm_spec(&package.package);
        // Installed for this registry entry already: what npm resolved then
        // is what runs, until the registry names another version.
        let marker = dir.join(".encore-installed");
        let installed = std::fs::read_to_string(&marker).ok();
        if installed.as_deref() != Some(package.package.as_str())
            || !dir.join("node_modules").join(name).exists()
        {
            tracing::info!(
                "migration: installing {spec} with npm into {}",
                dir.display()
            );
            let (program, leading) = node.npm.split_first().ok_or("no npm to install with")?;
            let mut command = tokio::process::Command::new(program);
            command
                .args(leading)
                .args([
                    "install",
                    spec.as_str(),
                    "--save-exact",
                    "--no-audit",
                    "--no-fund",
                ])
                .current_dir(&dir)
                .env_clear()
                .envs(&env.vars)
                .env("PATH", node.path_with_node(env.path()))
                .kill_on_drop(true);
            let out = tokio::time::timeout(Duration::from_secs(600), command.output())
                .await
                .map_err(|_| {
                    format!(
                        "installing {} with npm took more than 10 minutes",
                        self.name
                    )
                })?
                .map_err(|e| format!("run npm: {e}"))?;
            if !out.status.success() {
                let said = String::from_utf8_lossy(&out.stderr);
                let tail: Vec<&str> = said.lines().rev().take(12).collect();
                let tail: Vec<&str> = tail.into_iter().rev().collect();
                return Err(format!(
                    "npm could not install {spec}:\n{}",
                    tail.join("\n")
                ));
            }
            std::fs::write(&marker, &package.package)
                .map_err(|e| format!("install {}: {e}", self.name))?;
        }
        npm_executable(&dir.join("node_modules").join(name), name)
    }

    /// Downloads and unpacks the agent's binary, once per version.
    async fn install_binary(&self, binary: &Binary) -> Result<PathBuf, String> {
        let base =
            cache_dir().ok_or("could not determine a cache directory to unpack the agent")?;
        let version = match self.version.as_str() {
            "" => "latest",
            version => version,
        };
        let dir = base
            .join("agents")
            .join(sanitize(&self.id))
            .join(sanitize(version));
        let done = dir.join(".unpacked");
        if done.exists() {
            return Ok(dir);
        }
        let bytes = super::http()
            .get(&binary.archive)
            .timeout(Duration::from_secs(600))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| format!("download {}: {e}", self.name))?
            .bytes()
            .await
            .map_err(|e| format!("download {}: {e}", self.name))?;
        let expected = match &binary.sha256 {
            Some(sha) => Ok(sha.clone()),
            None => github_digest(&binary.archive).await,
        };
        verify(self, &bytes, expected)?;
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("unpack {}: {e}", self.name))?;
        let name = binary.archive.rsplit('/').next().unwrap_or("archive");
        let name = name.split(['?', '#']).next().unwrap_or(name);
        let archive = dir.join(name);
        std::fs::write(&archive, &bytes).map_err(|e| format!("unpack {}: {e}", self.name))?;
        unpack(&archive, &dir).await?;
        let _ = std::fs::remove_file(&archive);
        std::fs::write(&done, b"").map_err(|e| format!("unpack {}: {e}", self.name))?;
        Ok(dir)
    }
}

/// An npm package spec bounded by the version the registry names: at most
/// it, and the newest npm hands out (`pkg@0.0.0 - 1.2.3`). The registry can
/// name a version npm does not give out yet — just published, or held back
/// by the developer's `min-release-age` — and an exact pin would then fail,
/// as Zed found. Returns the package's name and the spec.
fn bounded_npm_spec(package: &str) -> (&str, String) {
    let Some((name, version)) = package.rsplit_once('@') else {
        return (package, package.to_string());
    };
    if name.is_empty() {
        return (package, package.to_string());
    }
    let semver = version.split(['-', '+']).next().unwrap_or_default();
    let is_version =
        semver.split('.').count() == 3 && semver.split('.').all(|p| p.parse::<u64>().is_ok());
    match is_version {
        true => (name, format!("{name}@0.0.0 - {version}")),
        false => (name, package.to_string()),
    }
}

/// The script an installed npm package runs as: its `bin`.
fn npm_executable(package_dir: &Path, name: &str) -> Result<PathBuf, String> {
    let manifest = std::fs::read_to_string(package_dir.join("package.json"))
        .map_err(|e| format!("read {name}'s package.json: {e}"))?;
    let manifest: serde_json::Value =
        serde_json::from_str(&manifest).map_err(|e| format!("read {name}'s package.json: {e}"))?;
    let unscoped = name.rsplit('/').next().unwrap_or(name);
    let bin = match &manifest["bin"] {
        serde_json::Value::String(bin) => Some(bin.clone()),
        serde_json::Value::Object(bins) => bins
            .get(unscoped)
            .or_else(|| bins.values().next())
            .and_then(|v| v.as_str())
            .map(str::to_string),
        _ => None,
    }
    .ok_or_else(|| format!("{name} does not declare a `bin` executable in package.json"))?;
    Ok(package_dir.join(bin))
}

/// Whether a binary's download can be checked: the registry gives its
/// sha256, or it is a GitHub release asset, whose digest GitHub publishes.
fn checkable(binary: &Binary) -> bool {
    binary.sha256.is_some() || github_asset(&binary.archive).is_some()
}

/// What an agent whose download can't be checked needs: the developer's
/// own install, or an entry in their settings.
fn unchecked(entry: &Entry) -> String {
    let command = command_of(entry).unwrap_or(&entry.id);
    format!(
        "`{command}` on PATH (install {} yourself), or `[migrate.agents.{}]` in your \
         settings",
        entry.name, entry.id
    )
}

/// Whether `bytes` are what was published (`expected`, or why it is not
/// known). A download that can't be checked is not run: a compromised
/// origin would otherwise run as the developer, with their credentials.
fn verify(entry: &Entry, bytes: &[u8], expected: Result<String, String>) -> Result<(), String> {
    let expected = expected.map_err(|why| {
        format!(
            "{} can't be checked ({why}), so it is not run. It needs {}",
            entry.name,
            unchecked(entry)
        )
    })?;
    let got = hex::encode(sha2::Sha256::digest(bytes));
    if !got.eq_ignore_ascii_case(&expected) {
        return Err(format!(
            "the download of {} is not what was published (sha256 {got}, expected {expected}): \
             not starting it",
            entry.name
        ));
    }
    Ok(())
}

/// The owner, repository, tag and asset of a GitHub release download.
fn github_asset(url: &str) -> Option<(&str, &str, &str, &str)> {
    let rest = url.strip_prefix("https://github.com/")?;
    let mut parts = rest.splitn(6, '/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    if (parts.next()?, parts.next()?) != ("releases", "download") {
        return None;
    }
    Some((owner, repo, parts.next()?, parts.next()?))
}

/// The sha256 GitHub publishes for a release asset, or why there is none.
async fn github_digest(url: &str) -> Result<String, String> {
    let (owner, repo, tag, asset) =
        github_asset(url).ok_or("the registry gives no sha256 for it")?;
    let api = format!("https://api.github.com/repos/{owner}/{repo}/releases/tags/{tag}");
    let unknown = |e: String| format!("GitHub's digest for it could not be looked up: {e}");
    let response = super::http()
        .get(&api)
        .header("user-agent", "encore")
        .header("accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| unknown(e.to_string()))?;
    let text = response.text().await.map_err(|e| unknown(e.to_string()))?;
    let release: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| unknown(e.to_string()))?;
    let digest = release["assets"]
        .as_array()
        .and_then(|assets| assets.iter().find(|a| a["name"] == asset))
        .and_then(|a| a["digest"].as_str())
        .ok_or("neither the registry nor GitHub publishes a checksum for it")?;
    Ok(digest.strip_prefix("sha256:").unwrap_or(digest).to_string())
}

/// A name made safe to be one path component.
fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => c,
            _ => '_',
        })
        .collect()
}

/// Unpacks an archive with the system's own tools: `tar` for tarballs (and,
/// on Windows, zip files, which its bsdtar reads), `unzip` for zip files.
pub(super) async fn unpack(archive: &Path, into: &Path) -> Result<(), String> {
    let name = archive.to_string_lossy().to_lowercase();
    let mut command = if name.ends_with(".zip") && !cfg!(windows) {
        let mut c = tokio::process::Command::new("unzip");
        c.arg("-q").arg("-o").arg(archive).arg("-d").arg(into);
        c
    } else {
        let mut c = tokio::process::Command::new("tar");
        c.arg("-xf").arg(archive).arg("-C").arg(into);
        c
    };
    let out = command
        .output()
        .await
        .map_err(|e| format!("unpack {}: {e}", archive.display()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "unpack {}: {}",
            archive.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundled_registry_has_the_agents_the_signs_name() {
        let registry = Registry::bundled();
        assert!(registry.agents.len() > 10);
        for (id, _) in SIGNS {
            assert!(registry.get(id).is_some(), "the registry has no {id}");
        }
    }

    /// The upstream registry withdrew `agoragentic-acp` and its package notice
    /// advises against resolving it, so the bundled fallback must not offer it.
    #[test]
    fn the_bundled_registry_has_no_withdrawn_agent() {
        assert!(
            Registry::bundled().get("agoragentic-acp").is_none(),
            "the bundled registry still lists the withdrawn agoragentic-acp"
        );
    }

    /// Puts a command `name` that does nothing in `dir`, as this platform
    /// finds one on `PATH`: on Windows, a `.cmd` script unless `name` says
    /// what it is. Returns its path.
    fn command(dir: &Path, name: &str) -> PathBuf {
        if cfg!(windows) {
            let file = match Path::new(name).extension() {
                Some(_) => name.to_string(),
                None => format!("{name}.cmd"),
            };
            let path = dir.join(file);
            std::fs::write(&path, "@echo off\r\n").unwrap();
            return path;
        }
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    #[test]
    fn agents_set_up_here_come_first_and_the_last_used_before_them() {
        let home = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        // A folder alone is no sign it is installed.
        std::fs::create_dir_all(home.path().join(".copilot")).unwrap();
        command(bin.path(), "codex");
        command(bin.path(), "claude");
        let env = Env::from_environ(&[
            format!("HOME={}", home.path().display()),
            format!("PATH={}", bin.path().display()),
        ]);
        let agents = Registry::bundled().agents(&env, Some("codex-acp"));
        let found: Vec<&str> = agents
            .iter()
            .take_while(|a| a.found.is_some())
            .map(|a| a.id.as_str())
            .collect();
        assert_eq!(found, vec!["codex-acp", "claude-acp"]);
        assert!(agents[1].found.as_deref().unwrap().contains("`claude`"));
        // An npm agent lacks nothing: Encore brings Node.js if need be.
        assert_eq!(agents[1].missing, None);
    }

    #[test]
    fn a_download_that_can_t_be_checked_is_not_run() {
        let registry = Registry::bundled();
        let env = Env::from_environ(&[]);
        // Hosted by its maker, with no sha256: set up by the developer instead.
        let cursor = registry.get("cursor").unwrap();
        assert!(cursor.distribution.binary[platform()].sha256.is_none());
        let needs = missing(cursor, &env).unwrap();
        assert!(needs.contains("`[migrate.agents.cursor]`"), "{needs}");
        // A GitHub release asset can be checked against GitHub's digest.
        let junie = registry.get("junie").unwrap();
        assert!(junie.distribution.binary[platform()].sha256.is_none());
        assert_eq!(missing(junie, &env), None);

        let bytes = b"an agent";
        let sha = hex::encode(sha2::Sha256::digest(bytes));
        assert!(verify(cursor, bytes, Ok(sha.clone())).is_ok());
        assert!(
            verify(cursor, bytes, Ok(sha.replace('a', "b")))
                .unwrap_err()
                .contains("not what was published")
        );
        let refused = verify(
            cursor,
            bytes,
            Err("GitHub's digest could not be looked up".into()),
        )
        .unwrap_err();
        assert!(refused.contains("is not run"), "{refused}");
    }

    #[tokio::test]
    async fn an_agent_installed_here_runs_as_installed() {
        let bin = tempfile::tempdir().unwrap();
        let cursor = Registry::bundled().get("cursor").unwrap().clone();
        // "cursor-agent", or "cursor-agent.cmd" on Windows.
        let name = command_of(&cursor).unwrap();
        let on_path = command(bin.path(), name);
        let env = Env::from_environ(&[format!("PATH={}", bin.path().display())]);
        // Its download can't be checked, but nothing needs downloading.
        assert_eq!(missing(&cursor, &env), None);
        assert!(found(&cursor, &env).unwrap().contains(&format!("`{name}`")));
        let launch = cursor.launch(&env).await.unwrap();
        assert_eq!(launch.program, on_path);
        assert_eq!(launch.args, cursor.distribution.binary[platform()].args);

        // Not installed: what it needs says how to get it.
        let needs = missing(&cursor, &Env::from_environ(&[])).unwrap();
        assert!(needs.starts_with(&format!("`{name}` on PATH")), "{needs}");

        // One whose download can be checked runs as downloaded, the version
        // the registry pins, whatever is on PATH.
        let registry = Registry::bundled();
        let goose = registry.get("goose").unwrap();
        let goose_bin = goose.distribution.binary.get(platform()).unwrap();
        assert!(checkable(goose_bin));
        command(bin.path(), command_of(goose).unwrap());
        assert_eq!(installed(goose, &env), None);
    }

    #[test]
    fn a_relative_path_entry_is_not_searched() {
        // Relative entries would resolve against wherever the daemon runs.
        let dir = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
        command(dir.path(), "cursor-agent");
        let relative = dir.path().file_name().unwrap().to_string_lossy();
        let env = Env::from_environ(&[format!("PATH={relative}")]);
        assert_eq!(env.which("cursor-agent"), None);
        let env = Env::from_environ(&[format!("PATH={}", dir.path().display())]);
        assert!(env.which("cursor-agent").is_some());
    }

    #[test]
    fn npm_versions_are_bounded_not_pinned() {
        assert_eq!(
            bounded_npm_spec("@agentclientprotocol/claude-agent-acp@0.94.0"),
            (
                "@agentclientprotocol/claude-agent-acp",
                "@agentclientprotocol/claude-agent-acp@0.0.0 - 0.94.0".to_string()
            )
        );
        assert_eq!(
            bounded_npm_spec("plain@1.2.3-beta.1"),
            ("plain", "plain@0.0.0 - 1.2.3-beta.1".to_string())
        );
        assert_eq!(
            bounded_npm_spec("@scope/name"),
            ("@scope/name", "@scope/name".to_string())
        );
        assert_eq!(
            bounded_npm_spec("name@latest"),
            ("name", "name@latest".to_string())
        );
    }

    #[test]
    fn an_npm_package_runs_its_bin() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("package.json"),
            r#"{ "name": "@scope/agent", "bin": { "agent": "dist/index.js", "other": "x.js" } }"#,
        )
        .unwrap();
        assert_eq!(
            npm_executable(dir.path(), "@scope/agent").unwrap(),
            dir.path().join("dist/index.js")
        );
        std::fs::write(dir.path().join("package.json"), r#"{ "bin": "cli.js" }"#).unwrap();
        assert_eq!(
            npm_executable(dir.path(), "plain").unwrap(),
            dir.path().join("cli.js")
        );
    }

    #[tokio::test]
    async fn an_agent_of_the_developers_own_comes_first_and_runs_as_they_say() {
        let bin = tempfile::tempdir().unwrap();
        let mine = command(bin.path(), "my-agent");
        let mut custom = BTreeMap::new();
        custom.insert(
            "claude-acp".to_string(),
            Custom {
                name: Some("My Claude".into()),
                command: "my-agent".into(),
                args: vec!["--acp".into()],
                env: BTreeMap::from([("X".into(), "1".into())]),
            },
        );
        let registry = Registry::bundled().with_custom(custom);
        let home = tempfile::tempdir().unwrap();
        let env = Env::from_environ(&[
            format!("PATH={}", bin.path().display()),
            format!("HOME={}", home.path().display()),
        ]);
        let entry = registry.get("claude-acp").unwrap();
        assert_eq!(entry.name, "My Claude");
        assert_eq!(
            registry
                .agents
                .iter()
                .filter(|a| a.id == "claude-acp")
                .count(),
            1
        );
        let launch = entry.launch(&env).await.unwrap();
        assert_eq!(launch.program, mine);
        assert_eq!(launch.args, vec!["--acp"]);
        assert_eq!(launch.env["X"], "1");
        let agents = registry.agents(&env, None);
        assert_eq!(agents[0].id, "claude-acp");
        assert_eq!(agents[0].found.as_deref(), Some("your settings"));
    }

    /// Windows' own environment names it `Path`, and a variable in any case
    /// is the one.
    #[cfg(windows)]
    #[test]
    fn a_path_named_in_any_case_is_searched_on_windows() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("cursor-agent.cmd");
        std::fs::write(&agent, "@echo off\r\n").unwrap();
        let env = Env::from_environ(&[format!("Path={}", dir.path().display())]);
        assert_eq!(env.path(), Some(dir.path().to_str().unwrap()));
        assert_eq!(env.which("cursor-agent"), Some(agent));
    }
}
