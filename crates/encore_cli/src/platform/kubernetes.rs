//! `encore platform kubernetes` — pointing `kubectl` at an environment's clusters.
//!
//! Two commands that are really one feature. [`Configure`] writes an entry into
//! the user's kubeconfig for each of an environment's clusters, and the entry it
//! writes names this CLI as the credential plugin; `kubectl` then runs
//! [`exec_credentials`] whenever it needs a token. Neither talks to a cluster —
//! every request goes through the platform's `k8s-api-proxy`, authenticated with
//! the same access token everything else here uses, so cluster access follows
//! Encore Cloud permissions and there are no cluster credentials on disk.
//!
//! The kubeconfig is edited, never rewritten: it is the user's file, usually
//! holds clusters that have nothing to do with Encore, and losing one of those
//! would be a far worse failure than not writing ours. So it is read as YAML
//! values rather than into typed structs, and only the entries this owns — those
//! named `encore_<app>_<env>` — are added, updated, or pruned.

use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use encore_lib::manifest::ManifestError;
use encore_lib::paths::RootError;
use encore_platform::env::{self as cloud_env, ENCORE_CLOUD, Env};
use encore_platform::kubernetes::{self as cloud_k8s, Cluster, Clusters};
use encore_platform::token::Access;
use encore_platform::{AuthError, PlatformConfig, PlatformError};
use serde_yaml_ng::{Mapping, Value};

use crate::located::Located;
use crate::report::{Hint, Outcome};
use crate::session::{self, Session};

/// The user entry every Encore context authenticates through. One per
/// kubeconfig, not one per environment: it names a command, and the command is
/// the same whichever environment is being reached.
const AUTH_USER: &str = "encore-proxy-auth";

/// The `encore platform kubernetes` subcommands.
#[derive(Subcommand)]
pub enum KubernetesCommands {
    /// Configure kubectl for an environment
    ///
    /// Adds a kubeconfig context for each cluster in the environment and selects
    /// the first one. Contexts for clusters that no longer exist are removed;
    /// unrelated entries are left untouched.
    Configure(Configure),

    /// Print an ExecCredential for kubectl
    ///
    /// Hidden because it is not for people: `kubectl` runs it, on the strength
    /// of the entry `configure` wrote, and reads a token from its stdout.
    #[command(name = "exec-credentials", hide = true)]
    ExecCredentials,
}

/// The arguments `encore platform kubernetes configure` takes.
#[derive(Debug, Args)]
pub struct Configure {
    /// Environment name as shown in the Platform Dashboard
    ///
    /// Must be an environment name; environment IDs and `@primary` are not supported.
    #[arg(short, long, value_name = "NAME")]
    pub env: String,
}

/// What went wrong.
#[derive(Debug, thiserror::Error)]
pub enum KubernetesError {
    #[error(transparent)]
    Root(#[from] RootError),

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    #[error(transparent)]
    Auth(#[from] AuthError),

    #[error(transparent)]
    Platform(#[from] PlatformError),

    #[error(transparent)]
    Other(#[from] anyhow::Error),

    /// The directory records no app id, so there is no environment to reach.
    #[error("this app is not linked to the Encore Platform")]
    NotLinked,

    /// The environment exists but runs on something other than Kubernetes.
    #[error("{env:?} has no Kubernetes clusters")]
    NoClusters { env: String },

    /// The environment runs on Encore Cloud's own infrastructure, so there is
    /// no cluster of the user's to point `kubectl` at. Arrived at rather than
    /// reported: see [`refused`].
    #[error(
        "{env:?} runs on Encore Cloud-managed infrastructure and has no Kubernetes clusters to configure"
    )]
    NotYourKubernetes { env: String },

    /// Nothing is running, so the environment has no infrastructure to point
    /// `kubectl` at. Also arrived at; see [`refused`].
    ///
    /// `why` comes from the platform's own account of the environment's state,
    /// so a deploy in flight and a deploy that failed do not claim to be the
    /// same thing.
    #[error("{env:?} {why}, so it has no clusters")]
    NothingDeployed { env: String, why: String },

    /// The file is not a kubeconfig. Refused rather than replaced: overwriting
    /// whatever this is would destroy it.
    #[error("{path} is not a kubeconfig file")]
    NotKubeConfig { path: String },

    #[error("could not read the kubeconfig at {path}")]
    ReadConfig {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("could not parse the kubeconfig at {path}")]
    ParseConfig {
        path: String,
        #[source]
        source: serde_yaml_ng::Error,
    },

    #[error("could not write the kubeconfig at {path}")]
    WriteConfig {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// There is no home directory and no `$KUBECONFIG`, so there is nowhere a
    /// kubeconfig could be.
    #[error("could not determine your kubeconfig path")]
    NoConfigPath,
}

impl Hint for KubernetesError {
    fn hint(&self) -> Option<&str> {
        match self {
            KubernetesError::NotLinked => {
                Some("run `encore platform link` to connect this app to the Encore Platform")
            }
            KubernetesError::NoClusters { .. } | KubernetesError::NotYourKubernetes { .. } => Some(
                "this command configures environments running in your own GCP, AWS, or Azure \
                 account; check the Platform Dashboard to see which cloud each environment uses",
            ),
            KubernetesError::NothingDeployed { .. } => Some(
                "deploy to this environment first by pushing to the `encore` remote \
                 or to the connected GitHub repository",
            ),
            KubernetesError::NotKubeConfig { .. } => Some(
                "a kubeconfig must have `apiVersion: v1` and `kind: Config`; \
                 set $KUBECONFIG to another path or move this file aside",
            ),
            KubernetesError::NoConfigPath => Some("set $KUBECONFIG to the kubeconfig file path"),
            KubernetesError::Root(err) => err.hint(),
            KubernetesError::Auth(err) => err.hint(),
            KubernetesError::Platform(err) => err.hint(),
            _ => None,
        }
    }
}

/// Runs an `encore platform kubernetes` subcommand.
pub fn run(cmd: KubernetesCommands) -> anyhow::Result<()> {
    match cmd {
        KubernetesCommands::Configure(args) => match configure(&args) {
            Ok(outcome) => {
                println!("{}", outcome.report);
                for warning in &outcome.warnings {
                    eprintln!("warning: {warning}");
                }
                Ok(())
            }
            Err(err) => crate::report::fail(&err),
        },
        KubernetesCommands::ExecCredentials => match exec_credentials() {
            Ok(json) => {
                println!("{json}");
                Ok(())
            }
            Err(err) => crate::report::fail(&err),
        },
    }
}

/// Where the platform is reached and what it is asked for.
///
/// A trait so the kubeconfig editing can be tested without a platform — which is
/// the part worth testing, since it rewrites a file the user owns.
trait Platform {
    fn clusters(&self, app: &str, env: &str) -> Result<Clusters, PlatformError>;

    /// What the environment is, asked only to explain a failure.
    fn env(&self, app: &str, env: &str) -> Result<Env, PlatformError>;

    /// The API base URL, which is also the host of the cluster proxy.
    fn config(&self) -> &PlatformConfig;
}

impl Platform for Session {
    fn clusters(&self, app: &str, env: &str) -> Result<Clusters, PlatformError> {
        self.runtime
            .block_on(cloud_k8s::clusters(&self.client, &self.token, app, env))
    }

    fn env(&self, app: &str, env: &str) -> Result<Env, PlatformError> {
        self.runtime
            .block_on(cloud_env::get(&self.client, &self.token, app, env))
    }

    fn config(&self) -> &PlatformConfig {
        self.client.config()
    }
}

/// Runs `encore platform kubernetes configure`.
fn configure(args: &Configure) -> Result<Outcome, KubernetesError> {
    let cwd = std::env::current_dir().map_err(|err| KubernetesError::Other(err.into()))?;
    let app = Located::find::<KubernetesError>(&cwd)?
        .app_id
        .ok_or(KubernetesError::NotLinked)?;

    let cloud = Session::connect::<KubernetesError>()?;
    let path = config_path()?;
    configure_with(&app, &args.env, &cloud, &path)
}

/// Configures `path` for `env`, given somewhere to ask about clusters.
fn configure_with(
    app: &str,
    env: &str,
    platform: &dyn Platform,
    path: &Path,
) -> Result<Outcome, KubernetesError> {
    let found = platform
        .clusters(app, env)
        .map_err(|err| refused(platform, app, env, err))?;
    // Not the usual path — the platform reports an environment with no clusters
    // as a failure rather than an empty list — but an empty list would leave
    // nothing to write, and saying so beats writing nothing silently.
    if found.clusters.is_empty() {
        return Err(KubernetesError::NoClusters {
            env: env.to_owned(),
        });
    }

    let mut config = read_config(path)?;
    let contexts = apply(&mut config, &found, platform.config())?;
    write_config(path, &config)?;

    Ok(Outcome::new(report(&found, &contexts, path)))
}

/// Turns a refusal into something the user can act on.
///
/// `ClustersForEnv` wraps every failure as a bare `internal` — no clusters, no
/// infrastructure yet, an unresolvable name — which reads as "the platform is
/// having trouble" when the usual cause is that this environment has no
/// clusters of the user's to point at. So the environment is fetched to see
/// which it is.
///
/// Two things can be said from that and nothing else is guessed at: an
/// environment with nothing deployed has no infrastructure, and one on Encore
/// Cloud's own infrastructure has no clusters the account holder could reach.
/// Its own failure is discarded — a diagnosis that goes wrong must not replace
/// the error it was sent to explain.
fn refused(platform: &dyn Platform, app: &str, env: &str, err: PlatformError) -> KubernetesError {
    if err.code() != Some("internal") {
        return KubernetesError::Platform(err);
    }
    match platform.env(app, env) {
        Ok(found) if found.state.kind.describe().is_some() => KubernetesError::NothingDeployed {
            env: env.to_owned(),
            why: found.state.kind.describe().unwrap_or_default().to_owned(),
        },
        Ok(found) if found.cloud == ENCORE_CLOUD => KubernetesError::NotYourKubernetes {
            env: env.to_owned(),
        },
        _ => KubernetesError::Platform(err),
    }
}

/// Rewrites `config` for `found`, returning the context name of each cluster in
/// the order the platform listed them.
fn apply(
    config: &mut Mapping,
    found: &Clusters,
    platform: &PlatformConfig,
) -> Result<Vec<String>, KubernetesError> {
    // The prefix is what marks a context as ours, both to update and to prune.
    // A single-cluster environment uses it unadorned, which is what makes the
    // common context name short enough to type.
    let prefix = format!("encore_{}_{}", found.app, found.env);
    let named = |cluster: &Cluster| {
        if found.clusters.len() > 1 {
            format!("{prefix}_{}", cluster.name)
        } else {
            prefix.clone()
        }
    };
    let contexts: Vec<String> = found.clusters.iter().map(named).collect();

    for (cluster, name) in found.clusters.iter().zip(&contexts) {
        let mut server = Mapping::new();
        server.insert("server".into(), cluster.proxy_url(platform)?.into());
        upsert(config, "clusters", name, "cluster", server.into());

        let mut context = Mapping::new();
        context.insert("cluster".into(), name.as_str().into());
        context.insert("user".into(), AUTH_USER.into());
        if !cluster.namespace.is_empty() {
            context.insert("namespace".into(), cluster.namespace.as_str().into());
        }
        upsert(config, "contexts", name, "context", context.into());
    }

    // Clusters this environment no longer has. Scoped to the prefix, so a
    // context somebody else wrote is never a candidate however it is named.
    prune(config, "clusters", &prefix, &contexts);
    prune(config, "contexts", &prefix, &contexts);

    upsert(config, "users", AUTH_USER, "user", auth_user());
    config.insert("current-context".into(), contexts[0].as_str().into());
    Ok(contexts)
}

/// The credential-plugin entry `kubectl` runs to get a token.
fn auth_user() -> Value {
    let mut exec = Mapping::new();
    exec.insert(
        "apiVersion".into(),
        "client.authentication.k8s.io/v1".into(),
    );
    exec.insert("command".into(), "encore".into());
    exec.insert(
        "args".into(),
        Value::Sequence(vec![
            "platform".into(),
            "kubernetes".into(),
            "exec-credentials".into(),
        ]),
    );
    exec.insert("env".into(), Value::Null);
    exec.insert(
        "installHint".into(),
        "Install encore for use with kubectl, see https://encore.dev".into(),
    );
    // Never interactive: the plugin must not try to log anybody in from under
    // kubectl. Being logged out is reported, and `encore auth login` fixes it.
    exec.insert("interactiveMode".into(), "Never".into());
    exec.insert("provideClusterInfo".into(), false.into());

    let mut user = Mapping::new();
    user.insert("exec".into(), exec.into());
    user.into()
}

/// Inserts or replaces the entry named `name` in the top-level list `list`.
///
/// kubeconfig's lists are `{name, <kind>: {...}}` records keyed by `name`, so
/// this is the closest thing the format has to a map assignment.
fn upsert(config: &mut Mapping, list: &str, name: &str, kind: &str, body: Value) {
    let mut entry = Mapping::new();
    entry.insert("name".into(), name.into());
    entry.insert(kind.into(), body);

    let entries = sequence(config, list);
    match entries.iter_mut().find(|item| named_as(item, name)) {
        Some(existing) => *existing = entry.into(),
        None => entries.push(entry.into()),
    }
}

/// Drops entries whose name starts with `prefix` but is not in `keep`.
fn prune(config: &mut Mapping, list: &str, prefix: &str, keep: &[String]) {
    sequence(config, list).retain(|item| {
        let Some(name) = name_of(item) else {
            return true;
        };
        !name.starts_with(prefix) || keep.iter().any(|kept| kept == name)
    });
}

/// The top-level list `list`, created empty if the file has none.
fn sequence<'a>(config: &'a mut Mapping, list: &str) -> &'a mut Vec<Value> {
    let entry = config
        .entry(list.into())
        .or_insert_with(|| Value::Sequence(Vec::new()));
    if !entry.is_sequence() {
        // A malformed list is replaced rather than refused: `read_config` has
        // already established this is a kubeconfig, and there is nothing to
        // preserve in a `clusters:` that is not a list of clusters.
        *entry = Value::Sequence(Vec::new());
    }
    entry.as_sequence_mut().expect("just ensured a sequence")
}

/// An entry's `name`, when it has one.
fn name_of(entry: &Value) -> Option<&str> {
    entry.as_mapping()?.get("name")?.as_str()
}

fn named_as(entry: &Value, name: &str) -> bool {
    name_of(entry) == Some(name)
}

/// Reads the kubeconfig, or an empty one when the file does not exist yet.
fn read_config(path: &Path) -> Result<Mapping, KubernetesError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(source) => {
            return Err(KubernetesError::ReadConfig {
                path: path.display().to_string(),
                source,
            });
        }
    };

    if text.trim().is_empty() {
        return Ok(fresh_config());
    }

    let value: Value =
        serde_yaml_ng::from_str(&text).map_err(|source| KubernetesError::ParseConfig {
            path: path.display().to_string(),
            source,
        })?;
    // A document of only comments or whitespace parses as null, and counts as
    // no config at all. Anything else that is not a mapping — a stray note, a
    // list — is someone else's file and must not be treated as an empty one,
    // because the next thing that happens is a write.
    let config = match value {
        Value::Null => fresh_config(),
        Value::Mapping(config) => config,
        _ => {
            return Err(KubernetesError::NotKubeConfig {
                path: path.display().to_string(),
            });
        }
    };
    if config.is_empty() {
        return Ok(fresh_config());
    }

    // Checked before anything is written: a file that is not a kubeconfig is
    // someone else's, and the only safe thing to do with it is stop.
    let is_kubeconfig = config.get("apiVersion").and_then(Value::as_str) == Some("v1")
        && config.get("kind").and_then(Value::as_str) == Some("Config");
    if !is_kubeconfig {
        return Err(KubernetesError::NotKubeConfig {
            path: path.display().to_string(),
        });
    }
    Ok(config)
}

/// The skeleton written when there is no kubeconfig yet.
fn fresh_config() -> Mapping {
    let mut config = Mapping::new();
    config.insert("apiVersion".into(), "v1".into());
    config.insert("kind".into(), "Config".into());
    config
}

/// Writes the kubeconfig back, creating its directory and keeping it private.
///
/// `0600` because the file names the contexts an account can reach; the token
/// itself is never written here, but kubeconfigs commonly do hold credentials
/// and loosening the mode of an existing one would be a surprise.
fn write_config(path: &Path, config: &Mapping) -> Result<(), KubernetesError> {
    let failed = |source: std::io::Error| KubernetesError::WriteConfig {
        path: path.display().to_string(),
        source,
    };

    let text = serde_yaml_ng::to_string(config)
        .map_err(|err| KubernetesError::Other(anyhow::anyhow!(err)))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(failed)?;
    }
    std::fs::write(path, text).map_err(failed)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(failed)?;
    }
    Ok(())
}

/// Where the kubeconfig lives.
///
/// `$KUBECONFIG` wins, as it does for `kubectl` itself; it may name several
/// files separated by the platform's path separator, and `kubectl` writes to the
/// first, so that is the one taken here.
fn config_path() -> Result<PathBuf, KubernetesError> {
    if let Some(configured) = std::env::var_os("KUBECONFIG")
        && let Some(first) = std::env::split_paths(&configured).find(|p| !p.as_os_str().is_empty())
    {
        return Ok(first);
    }
    // The user's own kubeconfig, which `ENCORE_HOME` doesn't move.
    dirs::home_dir()
        .map(|home| home.join(".kube").join("config"))
        .ok_or(KubernetesError::NoConfigPath)
}

/// What was configured, for the user to read.
fn report(found: &Clusters, contexts: &[String], path: &Path) -> String {
    let styled = crate::term::colors_enabled_stdout();
    let name = console::Style::new().cyan().force_styling(styled);
    let dim = console::Style::new().dim().force_styling(styled);

    let mut out = if found.clusters.len() == 1 {
        format!(
            "{} kubectl configured for cluster {} under context {}",
            crate::term::TICK,
            name.apply_to(&found.clusters[0].name),
            name.apply_to(&contexts[0]),
        )
    } else {
        let mut lines = format!(
            "{} kubectl configured for {} clusters:\n",
            crate::term::TICK,
            found.clusters.len()
        );
        for (i, (cluster, context)) in found.clusters.iter().zip(contexts).enumerate() {
            let active = if i == 0 { " (current)" } else { "" };
            lines.push_str(&format!(
                "\n  {}  {}{}",
                cluster.name,
                name.apply_to(context),
                active
            ));
        }
        lines
    };
    out.push_str(&format!("\n{}", dim.apply_to(path.display())));
    out
}

/// Runs `encore platform kubernetes exec-credentials`.
///
/// Kept out of `configure`'s connection path: this runs on every `kubectl`
/// command whose token has expired, and needs nothing but a token.
fn exec_credentials() -> Result<String, KubernetesError> {
    let runtime = crate::runtime()?;
    let source = session::authenticated_tokens::<KubernetesError>()?;
    let access = runtime.block_on(source.access())?;
    Ok(credential_json(&access))
}

/// The `ExecCredential` document `kubectl` reads from stdout.
fn credential_json(access: &Access) -> String {
    let mut status = serde_json::json!({ "token": access.token.expose() });
    if let Some(expiry) = access.expires_at() {
        // Without this `kubectl` caches nothing and runs this command — a
        // process spawn, and possibly a token refresh — before every request.
        status["expirationTimestamp"] = expiry.into();
    }
    let credential = serde_json::json!({
        "apiVersion": "client.authentication.k8s.io/v1",
        "kind": "ExecCredential",
        "status": status,
    });
    serde_json::to_string_pretty(&credential).expect("a json object serializes")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A platform that answers with the given clusters.
    struct Scripted {
        found: Clusters,
        config: PlatformConfig,
        /// What `clusters` refuses with, if it refuses.
        refusal: Option<PlatformError>,
        /// The environment's `(state, cloud)`, or `None` if asking fails.
        env: Option<(&'static str, &'static str)>,
        /// Whether the environment was in fact asked about.
        asked_env: std::cell::Cell<bool>,
    }

    /// The platform answers with the environment's own name, which is what the
    /// context is named after — so the double has to echo it back too.
    fn named(found: &Clusters, env: &str) -> Clusters {
        let mut found = found.clone();
        found.env = env.to_owned();
        found
    }

    impl Scripted {
        /// One cluster per `(name, namespace)`, for app `shop-a4b2`, env `prod`.
        fn with(clusters: &[(&str, &str)]) -> Self {
            let listing = serde_json::json!({
                "app": "shop-a4b2",
                "env": "prod",
                "clusters": clusters
                    .iter()
                    .enumerate()
                    .map(|(i, (name, namespace))| serde_json::json!({
                        "env_id": "env-1",
                        "res_id": format!("res-{i}"),
                        "name": name,
                        "namespace": namespace,
                    }))
                    .collect::<Vec<_>>(),
            });
            Scripted {
                found: serde_json::from_value(listing).unwrap(),
                config: PlatformConfig::new("https://api.encore.dev", "9.9.9").unwrap(),
                refusal: None,
                env: Some(("ready", "gcp")),
                asked_env: std::cell::Cell::new(false),
            }
        }

        /// One that refuses, for an environment in the given state and cloud.
        fn refusing(code: &str, env: Option<(&'static str, &'static str)>) -> Self {
            Scripted {
                refusal: Some(PlatformError::Api(encore_platform::ApiError {
                    status: if code == "internal" { 500 } else { 403 },
                    code: code.to_owned(),
                    detailed_error: String::new(),
                    detail: None,
                })),
                env,
                ..Scripted::with(&[("eu", "")])
            }
        }
    }

    impl Platform for Scripted {
        fn clusters(&self, _app: &str, env: &str) -> Result<Clusters, PlatformError> {
            match &self.refusal {
                Some(err) => Err(PlatformError::Api(match err {
                    PlatformError::Api(api) => api.clone(),
                    other => panic!("cannot clone {other:?}"),
                })),
                None => Ok(named(&self.found, env)),
            }
        }

        fn env(&self, _app: &str, env: &str) -> Result<Env, PlatformError> {
            self.asked_env.set(true);
            let Some((state, cloud)) = self.env else {
                return Err(PlatformError::Api(encore_platform::ApiError {
                    status: 503,
                    code: "unavailable".to_owned(),
                    detailed_error: String::new(),
                    detail: None,
                }));
            };
            Ok(serde_json::from_value(serde_json::json!({
                "slug": env,
                "state": {"type": state},
                "cloud": cloud,
            }))
            .unwrap())
        }

        fn config(&self) -> &PlatformConfig {
            &self.config
        }
    }

    /// Configures into a temporary kubeconfig, returning it parsed back.
    fn configure_into(existing: Option<&str>, platform: &Scripted) -> (Mapping, Outcome) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kube").join("config");
        if let Some(text) = existing {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
        }
        let outcome = configure_with("shop-a4b2", "prod", platform, &path).unwrap();
        let written: Value =
            serde_yaml_ng::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        (written.as_mapping().unwrap().clone(), outcome)
    }

    /// The named entry of a top-level list.
    fn entry<'a>(config: &'a Mapping, list: &str, name: &str) -> &'a Mapping {
        config
            .get(list)
            .and_then(Value::as_sequence)
            .unwrap_or_else(|| panic!("no {list} list"))
            .iter()
            .find(|item| named_as(item, name))
            .unwrap_or_else(|| panic!("no {list} entry named {name}"))
            .as_mapping()
            .unwrap()
    }

    fn names(config: &Mapping, list: &str) -> Vec<String> {
        config
            .get(list)
            .and_then(Value::as_sequence)
            .map(|items| {
                items
                    .iter()
                    .filter_map(name_of)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// A kubeconfig holding somebody else's cluster, and a comment-free shape we
    /// can compare against.
    const EXISTING: &str = "apiVersion: v1\n\
        kind: Config\n\
        current-context: work\n\
        clusters:\n\
        - name: work\n  \
          cluster:\n    \
            server: https://k8s.example.com\n\
        contexts:\n\
        - name: work\n  \
          context:\n    \
            cluster: work\n    \
            user: work-admin\n\
        users:\n\
        - name: work-admin\n  \
          user:\n    \
            token: sekrit\n";

    #[test]
    fn writes_a_context_for_a_single_cluster() {
        let (config, _) = configure_into(None, &Scripted::with(&[("eu", "shop")]));

        let context = entry(&config, "contexts", "encore_shop-a4b2_prod")
            .get("context")
            .unwrap();
        assert_eq!(
            context.get("cluster").unwrap().as_str(),
            Some("encore_shop-a4b2_prod")
        );
        assert_eq!(context.get("user").unwrap().as_str(), Some(AUTH_USER));
        assert_eq!(context.get("namespace").unwrap().as_str(), Some("shop"));
        assert_eq!(
            config.get("current-context").unwrap().as_str(),
            Some("encore_shop-a4b2_prod")
        );
    }

    /// `kubectl` points at the platform's proxy, never at a cluster directly.
    #[test]
    fn points_the_cluster_at_the_platform_proxy() {
        let (config, _) = configure_into(None, &Scripted::with(&[("eu", "")]));

        let server = entry(&config, "clusters", "encore_shop-a4b2_prod")
            .get("cluster")
            .unwrap()
            .get("server")
            .unwrap();
        assert_eq!(
            server.as_str(),
            Some("https://api.encore.dev/k8s-api-proxy/env-1/res-0/")
        );
    }

    /// An environment with no namespace of its own leaves `kubectl`'s default
    /// alone rather than writing an empty one.
    #[test]
    fn omits_the_namespace_when_the_platform_names_none() {
        let (config, _) = configure_into(None, &Scripted::with(&[("eu", "")]));

        let context = entry(&config, "contexts", "encore_shop-a4b2_prod")
            .get("context")
            .unwrap();
        assert!(context.get("namespace").is_none());
    }

    /// With several clusters the name is needed to tell the contexts apart; with
    /// one it would only make the name longer.
    #[test]
    fn qualifies_context_names_only_when_there_is_more_than_one_cluster() {
        let (config, _) = configure_into(None, &Scripted::with(&[("eu", ""), ("us", "")]));

        assert!(names(&config, "contexts").contains(&"encore_shop-a4b2_prod_eu".to_owned()));
        assert!(names(&config, "contexts").contains(&"encore_shop-a4b2_prod_us".to_owned()));
        assert_eq!(
            config.get("current-context").unwrap().as_str(),
            Some("encore_shop-a4b2_prod_eu")
        );
    }

    /// The whole point of editing rather than writing: someone's other clusters
    /// have to still be there afterwards.
    #[test]
    fn leaves_everything_it_does_not_own_alone() {
        let (config, _) = configure_into(Some(EXISTING), &Scripted::with(&[("eu", "")]));

        assert!(names(&config, "clusters").contains(&"work".to_owned()));
        assert!(names(&config, "contexts").contains(&"work".to_owned()));
        assert!(names(&config, "users").contains(&"work-admin".to_owned()));
        assert_eq!(
            entry(&config, "users", "work-admin")
                .get("user")
                .unwrap()
                .get("token")
                .unwrap()
                .as_str(),
            Some("sekrit")
        );
    }

    /// Running it twice must not accumulate duplicates.
    #[test]
    fn replaces_its_own_entries_rather_than_adding_more() {
        let platform = Scripted::with(&[("eu", "")]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        configure_with("shop-a4b2", "prod", &platform, &path).unwrap();
        configure_with("shop-a4b2", "prod", &platform, &path).unwrap();

        let written: Value =
            serde_yaml_ng::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let config = written.as_mapping().unwrap();
        assert_eq!(names(config, "contexts").len(), 1);
        assert_eq!(names(config, "clusters").len(), 1);
        assert_eq!(names(config, "users").len(), 1);
    }

    /// An environment that loses a cluster loses its context, so the kubeconfig
    /// never offers one that cannot be reached.
    #[test]
    fn prunes_contexts_for_clusters_the_environment_no_longer_has() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        configure_with(
            "shop-a4b2",
            "prod",
            &Scripted::with(&[("eu", ""), ("us", "")]),
            &path,
        )
        .unwrap();
        configure_with("shop-a4b2", "prod", &Scripted::with(&[("eu", "")]), &path).unwrap();

        let written: Value =
            serde_yaml_ng::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let config = written.as_mapping().unwrap();
        assert_eq!(names(config, "contexts"), ["encore_shop-a4b2_prod"]);
        assert_eq!(names(config, "clusters"), ["encore_shop-a4b2_prod"]);
    }

    /// Pruning is scoped to this app and environment: another environment's
    /// contexts share the `encore_` prefix but not the whole of it.
    #[test]
    fn does_not_prune_another_environments_contexts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        configure_with(
            "shop-a4b2",
            "staging",
            &Scripted::with(&[("eu", "")]),
            &path,
        )
        .unwrap();
        // A second environment, whose listing names itself `prod`.
        configure_with("shop-a4b2", "prod", &Scripted::with(&[("eu", "")]), &path).unwrap();

        let written: Value =
            serde_yaml_ng::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let contexts = names(written.as_mapping().unwrap(), "contexts");
        assert_eq!(contexts.len(), 2, "got {contexts:?}");
    }

    /// The entry `kubectl` runs must name the command's real path, or every
    /// request fails with a plugin that cannot be executed.
    #[test]
    fn names_this_commands_own_path_as_the_credential_plugin() {
        let (config, _) = configure_into(None, &Scripted::with(&[("eu", "")]));

        let exec = entry(&config, "users", AUTH_USER)
            .get("user")
            .unwrap()
            .get("exec")
            .unwrap();
        assert_eq!(exec.get("command").unwrap().as_str(), Some("encore"));
        let args: Vec<&str> = exec
            .get("args")
            .unwrap()
            .as_sequence()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(args, ["platform", "kubernetes", "exec-credentials"]);
        assert_eq!(exec.get("interactiveMode").unwrap().as_str(), Some("Never"));
    }

    /// A file that is not a kubeconfig is somebody else's; refusing is the only
    /// safe answer, since writing would destroy it.
    ///
    /// Both shapes are checked because they fail differently: a YAML *mapping*
    /// without the right `apiVersion`/`kind` is one test, and a document that is
    /// not a mapping at all — a note someone left — is the one that would
    /// otherwise be mistaken for an empty file and overwritten.
    #[test]
    fn refuses_to_write_over_a_file_that_is_not_a_kubeconfig() {
        for content in [
            "just some notes\n",
            "apiVersion: v2\nkind: Whatever\n",
            "- a\n- list\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config");
            std::fs::write(&path, content).unwrap();

            let err = configure_with("shop-a4b2", "prod", &Scripted::with(&[("eu", "")]), &path)
                .unwrap_err();
            assert!(
                matches!(err, KubernetesError::NotKubeConfig { .. }),
                "{content:?} gave {err:?}"
            );
            // And the file it refused is still there, unchanged.
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }
    }

    /// A file of nothing but comments is not somebody else's config — it is an
    /// empty one, and gets filled in.
    #[test]
    fn treats_a_file_with_no_content_as_a_new_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(&path, "# written by hand, then emptied\n").unwrap();

        configure_with("shop-a4b2", "prod", &Scripted::with(&[("eu", "")]), &path).unwrap();
        let written: Value =
            serde_yaml_ng::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            written.as_mapping().unwrap().get("kind").unwrap().as_str(),
            Some("Config")
        );
    }

    /// An environment on something other than Kubernetes has nothing to write,
    /// and says so rather than leaving an empty context behind.
    #[test]
    fn reports_an_environment_with_no_clusters() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let err = configure_with("shop-a4b2", "prod", &Scripted::with(&[]), &path).unwrap_err();

        assert!(
            matches!(err, KubernetesError::NoClusters { .. }),
            "got {err:?}"
        );
        assert!(!path.exists(), "nothing should have been written");
    }

    #[cfg(unix)]
    #[test]
    fn keeps_the_kubeconfig_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        configure_with("shop-a4b2", "prod", &Scripted::with(&[("eu", "")]), &path).unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "got {:o}", mode & 0o777);
    }

    #[test]
    fn tells_the_user_which_context_is_now_current() {
        let (_, outcome) = configure_into(None, &Scripted::with(&[("eu", "")]));
        assert!(outcome.report.contains("encore_shop-a4b2_prod"));
    }

    /// Runs `configure` against a platform that refuses, with no file involved.
    fn refused_by(platform: &Scripted) -> KubernetesError {
        let dir = tempfile::tempdir().unwrap();
        configure_with("shop-a4b2", "staging", platform, &dir.path().join("config")).unwrap_err()
    }

    /// The commonest case by far, and the one the platform cannot name: an app
    /// on Encore Cloud has no clusters of the user's to point kubectl at.
    #[test]
    fn explains_an_environment_that_runs_on_encore_cloud() {
        let err = refused_by(&Scripted::refusing("internal", Some(("ready", "encore"))));

        assert!(
            matches!(&err, KubernetesError::NotYourKubernetes { env } if env == "staging"),
            "got {err:?}"
        );
        assert!(err.hint().unwrap().contains("your own GCP"));
    }

    /// A state that is not running says so in the environment's own terms — a
    /// failed deploy and a deploy in flight are not the same situation.
    #[test]
    fn says_which_way_an_environment_is_not_running() {
        let err = refused_by(&Scripted::refusing(
            "internal",
            Some(("deploy_failed", "gcp")),
        ));
        assert!(
            matches!(&err, KubernetesError::NothingDeployed { why, .. }
                if why.contains("the last one failed")),
            "got {err:?}"
        );
    }

    /// An environment with nothing deployed has no infrastructure at all, which
    /// is a different thing to say and a different thing to do about it.
    #[test]
    fn explains_an_environment_with_nothing_deployed() {
        let err = refused_by(&Scripted::refusing("internal", Some(("inactive", "gcp"))));

        assert!(
            matches!(&err, KubernetesError::NothingDeployed { env, why }
                if env == "staging" && why == "has never been deployed to"),
            "got {err:?}"
        );
        assert!(err.hint().unwrap().contains("deploy"));
    }

    /// A running environment on the user's own cloud might be serverless or the
    /// platform might be unwell, and from here those look the same — so the
    /// platform's own error stands rather than a guess.
    #[test]
    fn keeps_the_platform_error_when_it_cannot_say_which() {
        let err = refused_by(&Scripted::refusing("internal", Some(("ready", "gcp"))));
        assert!(matches!(err, KubernetesError::Platform(_)), "got {err:?}");
    }

    /// A diagnosis that cannot be made leaves the original error alone.
    #[test]
    fn keeps_the_platform_error_when_the_environment_cannot_be_read() {
        let err = refused_by(&Scripted::refusing("internal", None));
        assert!(matches!(err, KubernetesError::Platform(_)), "got {err:?}");
    }

    /// A refusal the platform did name needs no second question.
    #[test]
    fn does_not_ask_about_a_refusal_that_names_itself() {
        let platform = Scripted::refusing("permission_denied", Some(("ready", "gcp")));
        let err = refused_by(&platform);

        assert!(matches!(err, KubernetesError::Platform(_)), "got {err:?}");
        assert!(!platform.asked_env.get());
    }

    /// Nor does a configure that succeeds.
    #[test]
    fn does_not_ask_about_the_environment_when_it_works() {
        let platform = Scripted::with(&[("eu", "")]);
        configure_into(None, &platform);
        assert!(!platform.asked_env.get());
    }

    /// `kubectl` reads this from stdout and caches the token until the expiry,
    /// so both fields have to be there and correctly named.
    #[test]
    fn prints_an_exec_credential_kubectl_can_cache() {
        let access = Access {
            token: encore_platform::Secret::new("tok-123"),
            expiry: Some(
                "2026-08-31T09:41:07Z"
                    .parse::<chrono::DateTime<chrono::Utc>>()
                    .unwrap(),
            ),
        };
        let json: serde_json::Value = serde_json::from_str(&credential_json(&access)).unwrap();

        assert_eq!(json["kind"], "ExecCredential");
        assert_eq!(json["apiVersion"], "client.authentication.k8s.io/v1");
        assert_eq!(json["status"]["token"], "tok-123");
        assert_eq!(
            json["status"]["expirationTimestamp"],
            "2026-08-31T09:41:07Z"
        );
    }

    /// A token with no stated expiry must not be given one: `kubectl` would
    /// cache it past the point the platform stops accepting it.
    #[test]
    fn omits_the_expiry_when_the_platform_did_not_state_one() {
        let access = Access {
            token: encore_platform::Secret::new("tok-123"),
            expiry: None,
        };
        let json: serde_json::Value = serde_json::from_str(&credential_json(&access)).unwrap();

        assert_eq!(json["status"]["token"], "tok-123");
        assert!(json["status"].get("expirationTimestamp").is_none());
    }
}
