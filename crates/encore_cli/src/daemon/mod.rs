//! The Encore v2 daemon.
//!
//! The daemon serves a gRPC API over a unix socket. It is started in the
//! background by the `encore` CLI and exits automatically when its socket is
//! removed (which is how a newer CLI hands off to a freshly started daemon).

// The daemon exposes a library-style API (run orchestration, infra drivers)
// that is not yet fully wired into the binary; suppress dead-code lints for the
// parts that are scaffolding for upcoming functionality.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use encore_os::ipc::{SocketIdentity, UnixListener, UnixStream};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::transport::{Channel, Endpoint, Server, Uri};
use tonic::{Request, Response, Status, Streaming};
use tower::service_fn;

pub mod api;
pub mod app_registry;
pub mod appref;
pub(crate) mod bug_reports;
pub mod build;
pub mod check;
pub(crate) mod checkouts;
pub(crate) mod clients;
pub(crate) mod components;
pub mod config;
pub mod dash;
pub mod exec;
pub(crate) mod external_databases;
pub mod identity;
pub mod infra;
mod ipc;
mod jobs;
pub(crate) mod js;
pub(crate) mod js_install;
pub(crate) mod mcp;
pub(crate) mod migrate;
pub mod namespaces;
pub mod openapi;
pub mod parser;
mod python;
pub mod run;
pub(crate) mod rust;
pub mod screenshot;
pub mod secrets;
pub mod store;
pub mod test;
pub mod trace;
pub(crate) mod validate;
pub mod workspace;

use encore_infra_emu::gcs::{Error as GcsError, FileStore, Store, WalkEntry};
use encore_lib::settings::ResolvedSettings;
use encore_parser::AppProto;
use encore_telemetry::otlp::items::TraceId;

use infra::InfraManager;
use infra::postgres::proxy::{self, ClusterRegistry, RegisteredCluster, RegistryBouncer};
use infra::postgres::roles::DatabaseRoles;
use infra::postgres::setup::{Migrations, ensure_database, migrations_for};
use infra::postgres::{ClusterId, ConnConfig, CreateParams, DatabaseSetup, cloud_database_name};
use run::namespace::cluster_id_with_namespace;
use run::resources::objects_data_dir;

pub mod pb {
    //! Generated protobuf types for the `encore.daemon.v2` package.
    tonic::include_proto!("encore.daemon.v2");
}

use pb::daemon_client::DaemonClient;
use pb::daemon_server::{Daemon, DaemonServer};

/// The default port for the daemon's database proxy. Falls back to an
/// OS-assigned port when it is already in use. Not 9500, which the Encore v1
/// daemon's proxy listens on (and exits over, if it stays taken): the two run
/// side by side (see `crate::v1`).
const DEFAULT_DB_PROXY_PORT: u16 = 9501;

pub use crate::version::VERSION;

/// The process identity shared by the daemon's telemetry recorders.
fn telemetry_resource() -> encore_telemetry::ResourceConfig {
    static INSTANCE_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    encore_telemetry::ResourceConfig {
        service_name: "encore.daemon".into(),
        instance_id: INSTANCE_ID
            .get_or_init(|| uuid::Uuid::new_v4().to_string())
            .clone(),
        ..Default::default()
    }
}

/// A connected daemon client.
pub type Client = DaemonClient<Channel>;

/// The default path to the daemon's unix socket, in Encore's cache directory
/// (see [`encore_lib::paths::cache_dir`]), or, when that path is too long to
/// be a socket's, in a directory of its own under `/tmp` (see
/// [`encore_os::ipc::socket_path`]). The CLI connects to it and the daemon
/// listens on it, so this is the one place it is derived; the SDK's test mode
/// mirrors it (`encore_sdk_core::test_mode`).
pub fn default_socket_path() -> io::Result<PathBuf> {
    let cache = encore_lib::paths::cache_dir()
        .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "could not determine user cache dir"))?;
    encore_os::ipc::socket_path(cache.join("encore.sock"))
}

/// Stops the processes a daemon that was killed left running, then has this
/// daemon's stopped should it be killed too (see
/// [`encore_os::process::guard`]): its guard is `encore daemon-guard`.
///
/// A daemon stops what it started when it stops, but one that is killed
/// (`SIGKILL`, the OOM killer) runs no code on the way out, and its services
/// would run on, holding their ports, until someone found them. Windows needs
/// none of this: there the processes are in Job Objects the OS closes.
#[cfg(unix)]
async fn guard_processes() {
    use encore_os::process::guard;

    let root = match encore_lib::paths::cache_dir() {
        Some(cache) => cache.join("processes"),
        None => {
            tracing::warn!("could not determine user cache dir; processes are not guarded");
            return;
        }
    };
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            tracing::warn!(%error, "could not locate the encore binary; processes are not guarded");
            return;
        }
    };

    let swept = {
        let root = root.clone();
        tokio::task::spawn_blocking(move || guard::sweep(&root)).await
    };
    if let Ok(groups @ 1..) = swept {
        tracing::info!(
            groups,
            "stopped processes a daemon that was killed left running"
        );
    }

    let installed = guard::install(&root, |dir| {
        let mut command = std::process::Command::new(&exe);
        command
            .arg("daemon-guard")
            .arg(dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        command
    });
    if let Err(error) = installed {
        tracing::warn!(%error, "could not guard the processes the daemon starts");
    }
}

/// Has the processes the daemon starts asked to stop with Ctrl-Break, as Unix
/// asks with SIGTERM, through `encore ctrl-break` if the daemon was
/// launched without a console. In that case each child has its own console,
/// which only an attached process can send Ctrl-Break on (see
/// [`encore_os::process::set_ctrl_break_helper`]). Without it they would be
/// killed at once, with no chance to finish what they are doing.
#[cfg(windows)]
fn set_ctrl_break_helper() {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(error) => {
            tracing::warn!(%error, "could not locate the encore binary; processes are killed when stopped");
            return;
        }
    };
    let set = encore_os::process::set_ctrl_break_helper(move |group, consoles| {
        let mut command = std::process::Command::new(&exe);
        command.arg("ctrl-break").arg(group.to_string());
        if consoles != [group] {
            for console in consoles {
                command.arg("--console").arg(console.to_string());
            }
        }
        command
    });
    if let Err(error) = set {
        tracing::warn!(%error, "could not set how processes are asked to stop");
    }
}

/// The path to the daemon's SQLite management database. It lives in the user's
/// config directory (durable state, unlike the cache-dir socket) and reuses the
/// legacy Go CLI's `encore.db` so the two daemons share tracked apps/namespaces.
///
/// Resolved through [`encore_lib::paths::config_dir`], so `$ENCORE_CONFIG_DIR`
/// relocates it exactly as it does for the Go CLI's `conf.Dir` — otherwise
/// setting that variable would silently split the two apart.
fn daemon_db_path() -> io::Result<PathBuf> {
    let config = encore_lib::paths::config_dir()
        .map_err(|err| io::Error::new(ErrorKind::NotFound, err.to_string()))?;
    Ok(config.join("encore.db"))
}

/// The absolute path of the app root — the directory holding `encore.app.json` —
/// as seen by every process a command starts.
///
/// It exists because `$PWD` cannot do this job. A command may be run from any
/// directory inside the app (the CLI walks up to find `encore.app.json`), so a
/// path built against `$PWD` differs depending on where the developer happened
/// to be standing. `$PWD` is also a shell convention rather
/// than a kernel one: invoked without a shell it is absent entirely, and
/// `$PWD/data` silently becomes the absolute path `/data`. This is stable, is
/// always set, and says at the call site what the path is relative to.
pub(crate) const APP_ROOT_ENV: &str = "ENCORE_ROOT";

/// The environment an app's processes should run in: the requesting client's,
/// with [`APP_ROOT_ENV`] set.
///
/// `environ` is the client's own environment as `KEY=VALUE` entries. A client
/// that sent none falls back to this daemon's, which keeps the result a
/// *complete* environment either way — callers never need an "inherit" case.
///
/// The app's `.env` files are not read here: what they set is in the parse
/// (`encore_parser::dotenv`), per service, and goes under this in each process
/// the app starts ([`with_dotenv`]).
fn app_environment(
    app_root: &Path,
    environ: &[String],
) -> std::collections::BTreeMap<String, String> {
    let mut env: std::collections::BTreeMap<String, String> = if environ.is_empty() {
        std::env::vars().collect()
    } else {
        environ
            .iter()
            .filter_map(|entry| entry.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    // It beats anything the client happened to have set: it states where the
    // app *is*, which is a fact rather than a preference, and a stale value
    // inherited from another app's shell would silently build paths into the
    // wrong tree.
    env.insert(
        APP_ROOT_ENV.to_string(),
        app_root.to_string_lossy().into_owned(),
    );
    env
}

/// The environment a process of the app starts in: `env` (an
/// [`app_environment`], or this daemon's when `None`) over `dotenv`, what the
/// app's `.env` files set for it (`encore_parser::dotenv::environment`). The
/// client's own variables win, as they do over a dotenv file anywhere: setting
/// one for a single command is how a developer overrides a file's value.
///
/// `None` when there is nothing to add to an inherited environment.
pub(crate) fn with_dotenv(
    env: Option<&std::collections::BTreeMap<String, String>>,
    mut dotenv: std::collections::BTreeMap<String, String>,
) -> Option<std::collections::BTreeMap<String, String>> {
    match env {
        Some(env) => {
            dotenv.extend(env.iter().map(|(k, v)| (k.clone(), v.clone())));
            Some(dotenv)
        }
        None if dotenv.is_empty() => None,
        None => {
            dotenv.extend(std::env::vars());
            Some(dotenv)
        }
    }
}

/// What the app's `.env` files set for a process of `service`, as `meta`
/// records it: the app root's, and the service's own over them; with `None`,
/// the app root's alone (see `encore_parser::dotenv::environment`). A value
/// may read secrets ([`resolve_dotenv`]).
pub(crate) fn meta_dotenv(
    meta: Option<&encore_lib::metapb::Data>,
    service: Option<&str>,
) -> std::collections::BTreeMap<String, encore_lib::dotenv::Value> {
    let Some(resources) = meta.and_then(|meta| meta.resources.as_ref()) else {
        return Default::default();
    };
    let own = service
        .and_then(|service| resources.services.get(service))
        .and_then(|service| service.def.as_ref())
        .map(|def| def.dotenv.as_slice())
        .unwrap_or_default();
    resources
        .dotenv
        .iter()
        .chain(own)
        .map(|var| (var.name.clone(), encore_lib::dotenv::Value::of_meta(var)))
        .collect()
}

/// `dotenv`, the `.env` values of a process of `service`, with the value of
/// each secret they read in place: the service's own secret of that name if
/// `meta` declares one, else the app's shared or global one, as `secrets`
/// holds them, the way the runtime config gives the service its secrets. A
/// value reading a secret with no value here is left out, as is every value
/// reading one when there is no service or no `secrets`: a process that is no
/// service's is given no secrets. Returns the values, and the names of those
/// left out with the secret each lacked.
pub(crate) fn resolve_dotenv(
    meta: Option<&encore_lib::metapb::Data>,
    service: Option<&str>,
    dotenv: std::collections::BTreeMap<String, encore_lib::dotenv::Value>,
    secrets: Option<&encore_lib::secrets_user::UserSecrets>,
) -> (
    std::collections::BTreeMap<String, String>,
    Vec<(String, String)>,
) {
    let secret = |name: &str| -> Option<String> {
        let (service, secrets) = (service?, secrets?);
        let own =
            meta.is_some_and(|meta| run::runtime_config::declares_own_secret(meta, service, name));
        secrets
            .get(own.then_some(service), name)
            .cloned()
            .or_else(|| {
                meta.is_some_and(|meta| {
                    run::runtime_config::is_optional_secret(meta, own.then_some(service), name)
                })
                .then(String::new)
            })
    };
    let mut env = std::collections::BTreeMap::new();
    let mut left_out = Vec::new();
    for (name, value) in dotenv {
        match value.resolve(secret) {
            Ok(value) => {
                env.insert(name, value);
            }
            Err(secret) => left_out.push((name, secret)),
        }
    }
    (env, left_out)
}

/// The daemon: what the API's handlers ([`api::Api`]) work with, and the
/// SDK core's orchestration streams (`encore.daemon.v2`). Cheap to clone:
/// every part of it is shared, so a clone is another handle to the same
/// daemon.
///
/// Work that goes on between requests, which a restart of the daemon would
/// stop, is checked in `Api::idle` (see `api/host.rs`).
#[derive(Clone)]
pub struct DaemonService {
    /// The routing table backing the daemon-wide database proxy. The `db`
    /// commands register a cluster here when they ensure it; the proxy looks it
    /// up by the routing token a client connects with.
    registry: Arc<ClusterRegistry>,
    /// The port the daemon-wide database proxy listens on.
    proxy_port: u16,
    /// The management database tracking apps and infra namespaces. `None` when
    /// it could not be opened (tracking is best-effort) or in tests.
    store: Option<Arc<store::DaemonStore>>,
    /// Active `encore test` test runs, keyed by `(app root, content fingerprint)`
    /// and ref-counted by the test streams that joined them. See [`test`].
    test_runs: Arc<test::TestRunRegistry>,
    /// Numbers the `encore exec` streams, for their ids. See [`exec`].
    exec_streams: Arc<std::sync::atomic::AtomicU64>,
    /// The dev dashboard each run registers itself with, so it appears there.
    /// `None` when the dashboard could not be started or in tests.
    dashboard: Option<dash::Dashboard>,
    /// Cancelled when the daemon is shutting down. In-flight runs observe it and
    /// stop, so their (otherwise open-ended) output streams end and tonic's
    /// graceful shutdown can complete instead of hanging on a running app.
    shutdown: CancellationToken,
    /// The secret values Encore Cloud supplies for local runs, and the poll that
    /// keeps a running app's copy current. See [`secrets`].
    secrets: Arc<secrets::SecretManager>,
    /// The apps the daemon has open: each one's run, which clients attach to
    /// rather than own. See [`workspace`].
    workspaces: Arc<workspace::Registry>,
    /// The work the daemon is running for clients that are not waiting on it:
    /// test runs. See [`jobs`].
    jobs: Arc<jobs::JobRegistry>,
    /// One-off system tests, run for a client. See [`validate`].
    validations: Arc<validate::Validations>,
}

impl DaemonService {
    /// Creates a daemon service with no database proxy wired up (proxy port 0,
    /// empty registry) and no management database. Used by tests and the
    /// `Default` impl.
    ///
    /// Each run builds its own [`InfraManager`](infra::InfraManager) from the
    /// application's resolved config (see [`run`](Self::run)); the registry +
    /// proxy port are only used by the `db` commands.
    pub fn new() -> Self {
        Self::with_proxy(Arc::new(ClusterRegistry::default()), 0)
    }

    /// Creates a daemon service that hands out DSNs pointing at the database
    /// proxy listening on `proxy_port`, registering clusters in `registry`. No
    /// management database is wired up.
    pub fn with_proxy(registry: Arc<ClusterRegistry>, proxy_port: u16) -> Self {
        Self::with_proxy_and_store(registry, proxy_port, None)
    }

    /// Like [`with_proxy`](Self::with_proxy), but also wires in the management
    /// database used to track apps and infra namespaces.
    pub fn with_proxy_and_store(
        registry: Arc<ClusterRegistry>,
        proxy_port: u16,
        store: Option<Arc<store::DaemonStore>>,
    ) -> Self {
        let shutdown = CancellationToken::new();
        let secrets = Arc::new(secrets::SecretManager::offline());
        let test_runs = Arc::new(test::TestRunRegistry::new());
        Self {
            registry,
            proxy_port,
            workspaces: workspace::Registry::new(workspace::Deps {
                dashboard: None,
                secrets: secrets.clone(),
                store: store.clone(),
                test_runs: test_runs.clone(),
                shutdown: shutdown.clone(),
            }),
            store,
            test_runs,
            exec_streams: Default::default(),
            dashboard: None,
            shutdown,
            secrets,
            jobs: Arc::default(),
            validations: Arc::default(),
        }
    }

    /// Rebuilds the workspace registry from the service's current parts. The
    /// `with_*` builders call it: they run before anything is open, so there is
    /// nothing in the old registry to carry over.
    fn rewire_workspaces(mut self) -> Self {
        self.workspaces = workspace::Registry::new(workspace::Deps {
            dashboard: self.dashboard.clone(),
            secrets: self.secrets.clone(),
            store: self.store.clone(),
            test_runs: self.test_runs.clone(),
            shutdown: self.shutdown.clone(),
        });
        self
    }

    /// Wires in the daemon-global dev dashboard each run registers itself with.
    /// [`serve`] starts it and passes it here.
    pub fn with_dashboard(mut self, dashboard: dash::Dashboard) -> Self {
        self.dashboard = Some(dashboard);
        self.rewire_workspaces()
    }

    /// Sets the token that, when cancelled, tells in-flight runs to stop so the
    /// daemon can shut down gracefully rather than hang on their open streams.
    /// [`serve`] wires this to its shutdown signal.
    pub fn with_shutdown_token(mut self, token: CancellationToken) -> Self {
        self.shutdown = token;
        self.rewire_workspaces()
    }

    /// Lets the daemon fetch the secret values Encore Cloud shares, and starts
    /// the poll that keeps a running app's copy current until `shutdown` is
    /// cancelled.
    ///
    /// `shutdown` is taken here rather than read from
    /// [`with_shutdown_token`](Self::with_shutdown_token), so the two cannot be
    /// called in the wrong order — a poller handed a token that is replaced
    /// afterwards would outlive the daemon.
    ///
    /// Only [`serve`] calls this: a `DaemonService` built any other way stays
    /// offline, so no test reaches the platform by accident.
    pub fn with_cloud_secrets(mut self, version: &str, shutdown: CancellationToken) -> Self {
        let manager = Arc::new(secrets::SecretManager::new(version));
        manager.spawn_poller(shutdown);
        self.secrets = manager;
        self.rewire_workspaces()
    }
}

impl Default for DaemonService {
    fn default() -> Self {
        Self::new()
    }
}

#[tonic::async_trait]
impl Daemon for DaemonService {
    type TestOrchestrationStream = TestOrchestrationStream;

    async fn test_orchestration(
        &self,
        req: Request<Streaming<pb::TestOrchestrationRequest>>,
    ) -> Result<Response<Self::TestOrchestrationStream>, Status> {
        use run::runtime_config::{EnvDesc, RuntimeConfigGenerator, service_at};

        // The first message carries the app ref (ENCORE_TEST). The client then
        // holds the stream open, requesting resource instances, and closes it to
        // end the test run.
        let mut inbound = req.into_inner();
        let first = inbound
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("missing initial TestInit"))?;
        let init = match first.msg {
            Some(pb::test_orchestration_request::Msg::Init(init)) => init,
            _ => {
                return Err(Status::invalid_argument(
                    "the first TestOrchestration message must be a TestInit",
                ));
            }
        };

        // Resolve the app, parse it (for metadata + the content fingerprint that
        // identifies the test run), and build the run's infrastructure.
        let app_root = test::resolve_app_root(&init.app_ref, &init.working_dir)?;
        tracing::info!(
            app_ref = %init.app_ref,
            app_root = %app_root.display(),
            pid = init.pid,
            "test orchestration: stream opened"
        );
        let identity = app_registry::track(&app_root);
        let test::ParsedApp {
            meta,
            fingerprint,
            suites,
            suite_usage,
        } = test::parse_app(&self.workspaces, &app_root).await?;
        // A service of the app's test session, which the session started
        // with its config: it asks for the data of the tests it works for.
        if !init.service.is_empty() {
            let session = test::system::Session::of_service(
                &self.workspaces,
                &self.test_runs,
                &app_root,
                &init.service,
            )
            .await?;
            let app_id = identity.app_id().to_string();
            let initialized = pb::TestOrchestrationResponse {
                msg: Some(pb::test_orchestration_response::Msg::Initialized(
                    pb::Initialized {
                        base_runtime_config: Some(Default::default()),
                        ..Default::default()
                    },
                )),
            };
            let (tx, rx) = mpsc::channel(16);
            let _ = tx.send(Ok(initialized)).await;
            tokio::spawn(test::system::drive_stream(
                test::system::StreamParams {
                    session,
                    meta: Arc::new(meta),
                    env: EnvDesc::test(app_id.clone(), app_id),
                    deploy_id: format!("clitest-{}", self.test_runs.next_stream_id(init.pid)),
                },
                inbound,
                tx,
                self.shutdown.clone(),
            ));
            return Ok(Response::new(Box::pin(ReceiverStream::new(rx))));
        }
        // A process in a system test suite's directory runs that suite's
        // tests: as no service, against the app's test session.
        let suite =
            test::system::suite_at(&suites, &app_root, Path::new(&init.working_dir)).cloned();

        let app_id = identity.app_id().to_string();
        let env = EnvDesc::test(app_id.clone(), app_id);

        let stream_id = self.test_runs.next_stream_id(init.pid);
        let test_run_id = infra::postgres::base32_u64(fingerprint);
        let deploy_id = format!("clitest-{stream_id}");

        // What to tell whoever runs the tests: `encore test` has said it
        // already, a test process its test runner started says it itself.
        let mut warnings = Vec::new();
        let resolver = secrets::SecretsForRun::new(app_root.clone(), Arc::clone(&self.secrets));
        if let Some(warning) = resolver.prime().await {
            tracing::warn!(
                app_ref = %init.app_ref,
                app_root = %app_root.display(),
                pid = init.pid,
                warning
            );
            warnings.push(warning);
        }
        // The values configured for tests, over what a run would see. A
        // malformed file ends the stream, as a wrong config value does.
        let secrets = resolver
            .for_tests()
            .map_err(|err| Status::failed_precondition(err.to_string()))?;

        // The app configs' values, as they are now: a one-off process gets no
        // live file. Wrong ones end the stream with where they are wrong.
        let (configs, config_warnings) =
            config::for_process(&app_root, &meta, &config::test_target())
                .map_err(Status::failed_precondition)?;
        for warning in config_warnings {
            tracing::warn!(app_root = %app_root.display(), "test orchestration: {warning}");
            warnings.push(warning);
        }

        // The service the process tests: the one its directory is in.
        let service = service_at(&meta, &app_root, Path::new(&init.working_dir));
        // What the app's .env files set for it, for a process `encore test`
        // did not start with them.
        let (dotenv, left_out) = resolve_dotenv(
            Some(&meta.data),
            service.as_deref(),
            meta_dotenv(Some(&meta.data), service.as_deref()),
            Some(&secrets),
        );
        for (name, secret) in left_out {
            let warning = format!(
                "{name} is left out of the test's environment: it reads the secret {secret}, \
                 which has no value for tests here"
            );
            tracing::warn!(app_root = %app_root.display(), "test orchestration: {warning}");
            warnings.push(warning);
        }
        let dotenv: std::collections::HashMap<String, String> = dotenv.into_iter().collect();

        // The base config hosts the service the process tests, or every
        // service outside one, with otherwise EMPTY infrastructure; each
        // resource instance is provisioned lazily and merged in by the
        // runtime. A process testing one service hosts it alone, so it is
        // given only that service's secrets and configs, as a run's is.
        let mut generator = RuntimeConfigGenerator::new(&meta, env.clone(), &deploy_id)
            .secrets(secrets)
            .configs(configs)
            .tested_service(service.clone())
            .redact(init.redact);
        if let Some(suite) = &suite {
            // The shared secrets and configs only the suite's code reads are
            // given to no service: the suite's process is given them here.
            let (secrets, configs) = test::system::suite_reads(&suite_usage, &suite.name);
            generator = generator.read_by_suite(secrets, configs);
            let session = test::system::Session::join(
                &self.workspaces,
                &self.test_runs,
                fingerprint,
                &app_root,
                suite,
                &init,
                &mut warnings,
            )
            .await?;
            let base = match session.base_config(generator).await {
                Ok(generator) => generator.for_tests(),
                Err(status) => {
                    session.leave(&self.shutdown).await;
                    return Err(status);
                }
            };
            let initialized = pb::TestOrchestrationResponse {
                msg: Some(pb::test_orchestration_response::Msg::Initialized(
                    pb::Initialized {
                        base_runtime_config: Some(base),
                        test_run_id,
                        stream_id,
                        // The services' subscriptions run in the services:
                        // the process delivers nothing itself.
                        subscription_filters: Vec::new(),
                        warnings,
                        env: dotenv,
                        system_test: Some(session.describe()),
                    },
                )),
            };
            let (tx, rx) = mpsc::channel(16);
            let _ = tx.send(Ok(initialized)).await;
            tokio::spawn(test::system::drive_stream(
                test::system::StreamParams {
                    session,
                    meta: Arc::new(meta),
                    env,
                    deploy_id,
                },
                inbound,
                tx,
                self.shutdown.clone(),
            ));
            return Ok(Response::new(Box::pin(ReceiverStream::new(rx))));
        }

        // No service, gateway or frontend runs: each is found at the endpoint
        // that answers a request with an error saying to mock what sent it, so
        // looking one up works.
        if let Some(dashboard) = &self.dashboard {
            use test::calls::Target;
            generator = generator
                .every_service_url(|service| dashboard.test_url(Target::Service, service))
                .every_gateway_url(|gateway| dashboard.test_url(Target::Gateway, gateway))
                .every_frontend_url(|frontend| dashboard.test_url(Target::Frontend, frontend));
        }
        let base = generator.for_tests();

        // Join (or create) the test run, keyed by the canonicalized app root and
        // the content fingerprint, ref-counted by the joining streams.
        let prebuilt = test::build_test_run(&app_root, fingerprint)?;
        let canonical = encore_lib::paths::canonicalize(&app_root).unwrap_or(app_root);
        let key = (canonical, fingerprint);
        let run = self.test_runs.acquire(key.clone(), || prebuilt).await;

        let meta = Arc::new(meta);
        let initialized = pb::TestOrchestrationResponse {
            msg: Some(pb::test_orchestration_response::Msg::Initialized(
                pb::Initialized {
                    base_runtime_config: Some(base),
                    test_run_id,
                    stream_id,
                    subscription_filters: test::subscription_filters(&meta),
                    warnings,
                    env: dotenv,
                    system_test: None,
                },
            )),
        };

        let (tx, rx) = mpsc::channel(16);
        // Buffered: delivered to the client once it starts reading the response.
        let _ = tx.send(Ok(initialized)).await;
        tokio::spawn(test::drive_stream(
            test::StreamParams {
                registry: self.test_runs.clone(),
                run,
                key,
                meta,
                env,
                deploy_id,
            },
            inbound,
            tx,
            self.shutdown.clone(),
        ));
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    type ExecOrchestrationStream = ExecOrchestrationStream;

    async fn exec_orchestration(
        &self,
        req: Request<Streaming<pb::ExecOrchestrationRequest>>,
    ) -> Result<Response<Self::ExecOrchestrationStream>, Status> {
        use run::runtime_config::{EnvDesc, RuntimeConfigGenerator, service_at};

        // The first message carries the app ref (ENCORE_EXEC). The client then
        // holds the stream open, requesting resources, and closes it when the
        // exec'd command exits.
        let mut inbound = req.into_inner();
        let first = inbound
            .message()
            .await?
            .ok_or_else(|| Status::invalid_argument("missing initial ExecInit"))?;
        let init = match first.msg {
            Some(pb::exec_orchestration_request::Msg::Init(init)) => init,
            _ => {
                return Err(Status::invalid_argument(
                    "the first ExecOrchestration message must be an ExecInit",
                ));
            }
        };

        // Resolve and parse the app; unlike test mode the content fingerprint
        // is irrelevant (the command runs against the checkout's run).
        let app_root = test::resolve_app_root(&init.app_ref, &init.working_dir)?;
        tracing::info!(
            app_ref = %init.app_ref,
            app_root = %app_root.display(),
            pid = init.pid,
            "exec orchestration: stream opened"
        );
        let identity = app_registry::track(&app_root);
        let test::ParsedApp { meta, .. } = test::parse_app(&self.workspaces, &app_root).await?;

        let app_id = identity.app_id().to_string();
        // The primary environment identity, matching `encore run`.
        let env = EnvDesc::local(app_id.clone(), app_id);

        let n = self
            .exec_streams
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stream_id = format!("{}-{n}", init.pid);
        let deploy_id = format!("cliexec-{stream_id}");

        let mut warnings = Vec::new();
        let resolver = secrets::SecretsForRun::new(app_root.clone(), Arc::clone(&self.secrets));
        if let Some(warning) = resolver.prime().await {
            tracing::warn!(
                app_ref = %init.app_ref,
                app_root = %app_root.display(),
                pid = init.pid,
                warning
            );
            warnings.push(warning);
        }
        let secrets = resolver.current();

        // The app configs' values, as they are now: a one-off process gets no
        // live file. Wrong ones end the stream with where they are wrong.
        let (configs, config_warnings) =
            config::for_process(&app_root, &meta, &config::exec_target())
                .map_err(Status::failed_precondition)?;
        for warning in config_warnings {
            tracing::warn!(app_root = %app_root.display(), "exec orchestration: {warning}");
            warnings.push(warning);
        }

        // The command is a client of the checkout's run, opened if it is not:
        // it calls the run's services and uses the run's infrastructure. After
        // the fetch, so that a database the app's team points elsewhere is
        // reached there.
        let client = exec::ExecClient::join(
            &self.workspaces,
            &self.secrets,
            &app_root,
            &init,
            &mut warnings,
        )
        .await?;

        // The base config hosts all services with otherwise EMPTY
        // infrastructure, finding each service at the run; each resource is
        // asked for as the command uses it and merged in by the runtime.
        let generator = RuntimeConfigGenerator::new(&meta, env.clone(), &deploy_id)
            .secrets(secrets)
            .configs(configs)
            .first_service(service_at(&meta, &app_root, Path::new(&init.working_dir)))
            .redact(init.redact);
        let base = match client.base_config(generator).await {
            Ok(generator) => generator.for_exec(),
            Err(status) => {
                client.leave().await;
                return Err(status);
            }
        };

        let initialized = pb::ExecOrchestrationResponse {
            msg: Some(pb::exec_orchestration_response::Msg::Initialized(
                pb::ExecInitialized {
                    base_runtime_config: Some(base),
                    exec_session_id: client.session_id().to_string(),
                    stream_id,
                    warnings,
                },
            )),
        };

        let (tx, rx) = mpsc::channel(16);
        // Buffered: delivered to the client once it starts reading the response.
        let _ = tx.send(Ok(initialized)).await;
        tokio::spawn(exec::drive_stream(
            client,
            Arc::new(meta),
            env,
            deploy_id,
            inbound,
            tx,
            self.shutdown.clone(),
        ));
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

/// The bidi-streaming response type returned by the `TestOrchestration` rpc.
type TestOrchestrationStream =
    Pin<Box<dyn Stream<Item = Result<pb::TestOrchestrationResponse, Status>> + Send>>;

/// The bidi-streaming response type returned by the `ExecOrchestration` rpc.
type ExecOrchestrationStream =
    Pin<Box<dyn Stream<Item = Result<pb::ExecOrchestrationResponse, Status>> + Send>>;

/// The app's metadata, from its checkout's parse (workspace ADR 0010):
/// started if it has none, so the app is parsed once whoever asks, and
/// re-parsed incrementally as its source changes. Caught up with the source
/// first. No session is opened for it. Source that doesn't parse is refused
/// with the parse's errors.
pub(crate) async fn app_meta(
    workspaces: &Arc<workspace::Registry>,
    app_root: &Path,
) -> Result<AppProto, Status> {
    let revision = workspaces.revision(app_root).await?;
    if revision.is_empty() {
        return Err(Status::failed_precondition(format!(
            "no source files found in {}",
            app_root.display()
        )));
    }
    if let Some(error) = revision.error_message() {
        return Err(Status::failed_precondition(error));
    }
    Ok(revision.meta().clone())
}

/// Where a database that is not on the cluster is instead, and what says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remapped {
    /// The server's URI, without its password, as
    /// `postgres://app@db.example.com:5432/users`.
    pub server: String,
    /// What remaps it, to be told after "remapped to the server by".
    pub by: &'static str,
}

/// The resource remaps the settings of the app at `app_root` give, as `encore
/// run` follows them: which of its topics are on an NSQ Encore doesn't run,
/// among them. Settings that don't load or parse are an error, as they are to
/// `encore run`.
pub(crate) fn settings_bindings(
    app_root: &Path,
) -> Result<encore_lib::settings::ResourceBindings, Status> {
    ResolvedSettings::for_app(app_root)
        .map_err(|e| Status::internal(format!("load app config: {e}")))?
        .resource_bindings()
        .map_err(|e| Status::invalid_argument(format!("resource config: {e}")))
}

/// The databases of the app at `app_root` that are on a server of their own,
/// and where: as its `[resources.postgres]` settings remap them, or as its team
/// points them elsewhere for local development on Encore Cloud (see
/// [`external_databases`]), which the settings win over.
///
/// Such a database is not on the cluster. Encore neither makes nor migrates
/// it, and a command that went to the cluster for it would act on a copy
/// there that the app never uses. Settings that don't load, or remaps that
/// don't parse, in the settings or on Encore Cloud, are an error, as they are
/// to `encore run`: they can't say that a database is not remapped.
pub(crate) fn remapped_databases(
    app_root: &Path,
    secrets: &secrets::SecretManager,
) -> Result<BTreeMap<String, Remapped>, Status> {
    let settings = ResolvedSettings::for_app(app_root)
        .map_err(|e| Status::internal(format!("load app config: {e}")))?
        .resource_bindings()
        .map_err(|e| Status::invalid_argument(format!("resource config: {e}")))?
        .postgres
        .into_iter()
        .map(|binding| (binding, "[resources.postgres] in the app's settings"));
    let cloud = external_databases::cloud_bindings(app_root, secrets)
        .map_err(|e| Status::invalid_argument(format!("resource config: {e}")))?
        .into_iter()
        .map(|binding| {
            (
                binding,
                "the app's external databases for Local on the Encore Platform",
            )
        });
    let mut remapped = BTreeMap::new();
    for ((name, binding), by) in settings.chain(cloud) {
        let encore_lib::settings::SqlBinding::Postgres {
            host,
            database,
            user,
            ..
        } = binding;
        let user = user.as_deref().unwrap_or("postgres");
        let server = format!("postgres://{user}@{host}/{database}");
        remapped.entry(name).or_insert(Remapped { server, by });
    }
    Ok(remapped)
}

/// Refuses database `db` of the app at `app_root` if it is remapped (see
/// [`remapped_databases`]), saying where it is instead.
pub(crate) fn refuse_remapped(
    app_root: &Path,
    secrets: &secrets::SecretManager,
    db: &str,
) -> Result<(), Status> {
    match remapped_databases(app_root, secrets)?.remove(db) {
        Some(Remapped { server, by }) => Err(Status::failed_precondition(format!(
            "database {db:?} is remapped to {server} by {by}; Encore does not manage it, so \
             connect to it directly"
        ))),
        None => Ok(()),
    }
}

/// The Encore names of the app's SQL databases, sorted.
fn database_names(meta: &AppProto) -> Vec<String> {
    let mut names: Vec<String> = meta
        .data
        .resources
        .as_ref()
        .map(|r| r.sql_databases.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// Resolves the requested database name against the app's databases. `_any_`
/// (and the empty string), used by IDE integrations that don't know names up
/// front, selects the first database; an unknown name is rejected.
pub(crate) fn resolve_db_name(meta: &AppProto, requested: &str) -> Result<String, Status> {
    let names = database_names(meta);
    if requested == "_any_" || requested.is_empty() {
        return names
            .into_iter()
            .next()
            .ok_or_else(|| Status::failed_precondition("this application has no SQL databases"));
    }
    if names.iter().any(|n| n == requested) {
        Ok(requested.to_string())
    } else {
        Err(Status::not_found(format!(
            "database {requested:?} not found in this application"
        )))
    }
}

/// The databases `encore postgres reset` should recreate: every one the app declares
/// when `all` is set, otherwise the requested names validated against them.
///
/// Unlike [`resolve_db_name`] there is no `_any_`: picking a database for a
/// caller that did not name one is fine for opening a shell and not for
/// dropping it.
fn reset_targets(meta: &AppProto, requested: &[String], all: bool) -> Result<Vec<String>, Status> {
    let declared = database_names(meta);
    if all {
        if !requested.is_empty() {
            return Err(Status::invalid_argument(
                "cannot specify database names together with `--all`",
            ));
        }
        return Ok(declared);
    }
    if requested.is_empty() {
        return Err(Status::invalid_argument(
            "specify a database to reset, or pass `--all`",
        ));
    }

    let mut targets: Vec<String> = Vec::with_capacity(requested.len());
    for name in requested {
        if !declared.iter().any(|db| db == name) {
            return Err(Status::not_found(format!(
                "database {name:?} not found in this application"
            )));
        }
        // Naming one twice would reset it twice, which is harmless but reports a
        // duplicate back.
        if !targets.contains(name) {
            targets.push(name.clone());
        }
    }
    targets.sort();
    Ok(targets)
}

/// The Encore names of the app's object-storage buckets, sorted.
fn bucket_names(meta: &AppProto) -> Vec<String> {
    let mut names: Vec<String> = meta
        .data
        .resources
        .as_ref()
        .map(|r| r.buckets.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// Validates that `bucket` is one of the app's declared buckets.
fn ensure_bucket_declared(meta: &AppProto, bucket: &str) -> Result<(), Status> {
    if bucket.is_empty() {
        return Err(Status::invalid_argument("a bucket name is required"));
    }
    if bucket_names(meta).iter().any(|n| n == bucket) {
        Ok(())
    } else {
        Err(Status::not_found(format!(
            "bucket {bucket:?} not found in this application"
        )))
    }
}

/// Configures `bucket` in `store` as the app declares it (whether it keeps
/// noncurrent versions, its class, lifecycle rules and retention), before the
/// daemon writes to or deletes from it, which it may do with no run (and so
/// no emulator that has set it) about.
pub(crate) async fn apply_declared_versioning(
    store: &FileStore,
    meta: &AppProto,
    bucket: &str,
) -> Result<(), Status> {
    let declared = meta
        .data
        .resources
        .as_ref()
        .and_then(|r| r.buckets.get(bucket));
    let settings = match declared {
        Some(declared) => run::resources::bucket_settings(declared),
        None => encore_infra_emu::gcs::BucketSettings {
            versioning: Some(false),
            ..Default::default()
        },
    };
    store
        .set_bucket_settings(bucket, settings)
        .await
        .map_err(|e| objects_status("configure the bucket", e))
}

/// Builds a [`FileStore`] over the on-disk object store for the app's
/// `(app, namespace)`. This is the same directory the run's emulator serves, so
/// the `objects` commands work whether or not a run is active. The namespace
/// is forked first if it is new (see [`namespaces`]).
async fn objects_store(app_root: &Path, namespace: Option<&str>) -> FileStore {
    let cluster_id = cluster_id_with_namespace(app_root, namespace);
    namespaces::ready_quietly(app_root, &cluster_id).await;
    FileStore::new(objects_data_dir(&cluster_id))
}

/// Lists a bucket's objects, treating a not-yet-created bucket directory (nothing
/// written to it yet) as empty rather than an error.
async fn walk_bucket(store: &FileStore, bucket: &str) -> Result<Vec<WalkEntry>, Status> {
    match store.walk(bucket, false).await {
        Ok(entries) => Ok(entries),
        Err(GcsError::NotExist) => Ok(Vec::new()),
        Err(e) => Err(Status::internal(format!("list objects in {bucket:?}: {e}"))),
    }
}

/// Maps an emulator store error to a gRPC status, surfacing "does not exist" as
/// not-found.
fn objects_status(context: &str, err: GcsError) -> Status {
    match err {
        GcsError::NotExist => Status::not_found(format!("{context}: does not exist")),
        e => Status::internal(format!("{context}: {e}")),
    }
}

/// Starts the database `db_name` of the checkout at `app_root` through the
/// checkout's session, when it has one open and the request is about the
/// session's own infra namespace. The session then reports the start, and
/// stops the database with the rest of Postgres when it is idle — as for a
/// database one of its services connected to. Starting it beside the session
/// would leave the session reporting it as not started.
///
/// `None` when there is no such session: the caller starts it itself. The
/// session's start migrates the database up, as a service's connection does,
/// so only a caller that wants that may use it.
async fn start_in_session(
    workspaces: &workspace::Registry,
    app_root: &Path,
    namespace: Option<&str>,
    db_name: &str,
) -> Option<Result<(), Status>> {
    Some(
        session_for(workspaces, app_root, namespace)?
            .control()
            .ensure_database(db_name)
            .await
            .map_err(|err| Status::unavailable(format!("start database {db_name:?}: {err}"))),
    )
}

/// The open workspace of the checkout at `app_root`, if it is in
/// `namespace` (its own when `None`): whose run a database move is the
/// business of.
fn session_for(
    workspaces: &workspace::Registry,
    app_root: &Path,
    namespace: Option<&str>,
) -> Option<Arc<workspace::Workspace>> {
    let workspace = workspaces.get(app_root)?;
    if namespace.is_some_and(|ns| ns != workspace.id.cluster.namespace) {
        return None;
    }
    Some(workspace)
}

/// Ensures the app's `Run` cluster is running and the given databases exist
/// (creating + migrating them), registers the cluster in `registry`, and returns
/// its routing token together with the registered cluster.
async fn ensure_and_register(
    registry: &ClusterRegistry,
    workspaces: &workspace::Registry,
    app_root: &Path,
    meta: &AppProto,
    databases: &[String],
    namespace: Option<&str>,
) -> Result<(String, RegisteredCluster), Status> {
    // What the checkout's session starts, it starts; the cluster is then up,
    // and making sure of it below only finds it so.
    let mut started = Vec::new();
    for db in databases {
        if let Some(result) = start_in_session(workspaces, app_root, namespace, db).await {
            result?;
            started.push(db);
        }
    }
    let (infra, cluster_id, conn) = ensure_cluster(app_root, namespace).await?;

    let driver_meta = infra.postgres().meta();
    let mut db_map = HashMap::new();
    for db in databases {
        let cloud_name = cloud_database_name(driver_meta, &cluster_id, db);
        if !started.contains(&db) {
            let migrations = migrations_for(meta, db);
            let setup = database_setup(
                &conn,
                &cloud_name,
                migrations.as_ref(),
                DatabaseRoles::for_driver(driver_meta, db),
            );
            infra
                .provision_database(&setup)
                .await
                .map_err(|e| Status::internal(format!("provision database {db:?}: {e}")))?;
        }
        db_map.insert(db.clone(), cloud_name);
    }

    let registered = RegisteredCluster {
        host: conn.host,
        superuser_username: conn.superuser.username,
        superuser_password: conn.superuser.password,
        tls: conn.tls,
        databases: db_map,
        // A connection through the proxy is a reason to keep the cluster
        // running: `encore postgres shell` left open is in use, however quiet. One
        // that comes after the cluster was stopped as idle starts it again.
        claim: Some(proxy::ClusterClaim {
            id: cluster_id.clone(),
            driver: infra.postgres().clone(),
            ensure: Some(ensure_again(app_root, namespace)),
        }),
    };
    let token = proxy::routing_token(&cluster_id);
    registry.register(token.clone(), registered.clone());
    Ok((token, registered))
}

/// What makes sure of the cluster of the checkout at `app_root` again, for a
/// proxy route that outlives the cluster's run: see
/// [`proxy::EnsureCluster`].
fn ensure_again(app_root: &Path, namespace: Option<&str>) -> proxy::EnsureCluster {
    let (app_root, namespace) = (app_root.to_path_buf(), namespace.map(str::to_string));
    Arc::new(move || {
        let (app_root, namespace) = (app_root.clone(), namespace.clone());
        Box::pin(async move {
            ensure_cluster(&app_root, namespace.as_deref())
                .await
                .map(|(_, _, conn)| conn.host)
                .map_err(|status| status.message().to_string())
        })
    })
}

/// Opens the telemetry store an app's history is read from, and says which
/// checkout's records to read out of it: this one's, unless another namespace
/// was asked for — whose store may be shared by checkouts this one can't name.
/// `test_session` reads what the checkout's test session recorded instead of
/// what the session `encore run` attaches to did.
async fn open_telemetry(
    app_root: &str,
    namespace: Option<&str>,
    test_session: bool,
) -> Result<(trace::TraceStore, Option<String>), Status> {
    let store = open_trace_store(app_root, namespace, test_session).await?;
    let checkout = namespace
        .filter(|ns| !ns.is_empty())
        .is_none()
        .then(|| workspace::WorkspaceId::resolve(Path::new(app_root)).worktree);
    Ok((store, checkout))
}

/// Opens the app's per-`(app, namespace)` local trace store — the same SQLite
/// file the run's local telemetry receiver writes to (WAL allows concurrent readers,
/// so no state is shared with an active run) — or, for `test_session`, the
/// one beside it that the namespace's test sessions write to.
async fn open_trace_store(
    app_root: &str,
    namespace: Option<&str>,
    test_session: bool,
) -> Result<trace::TraceStore, Status> {
    let app_root = PathBuf::from(app_root);
    let cluster_id = cluster_id_with_namespace(&app_root, namespace);
    let db_path = match test_session {
        false => run::resources::trace_db_path_for(&cluster_id),
        true => run::resources::test_trace_db_path(&cluster_id),
    };
    trace::TraceStore::open(&db_path)
        .await
        .map_err(|e| Status::internal(format!("open trace store: {e}")))
}

/// Parses a 32-char hex trace id.
pub(crate) fn parse_trace_id(hex: &str) -> Option<TraceId> {
    if hex.len() != 32 || !hex.is_ascii() {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    TraceId::from_slice(&id)
}

/// Resolves the app's Postgres driver, ensures its `Run` cluster (for the given
/// namespace) is running, and returns the infra manager, cluster id, and live
/// connection details.
pub(crate) async fn ensure_cluster(
    app_root: &Path,
    namespace: Option<&str>,
) -> Result<(InfraManager, ClusterId, ConnConfig), Status> {
    let config = ResolvedSettings::for_app(app_root)
        .map_err(|e| Status::internal(format!("load app config: {e}")))?;
    let driver = config
        .postgres_driver()
        .map_err(|e| Status::invalid_argument(format!("postgres driver config: {e}")))?;
    let infra = InfraManager::from_config(&driver);
    let cluster_id = cluster_id_with_namespace(app_root, namespace);
    namespaces::ready_quietly(app_root, &cluster_id).await;

    let status = infra
        .ensure_postgres_cluster(&CreateParams::new(cluster_id.clone()))
        .await
        .map_err(|e| Status::internal(format!("ensure local Postgres cluster: {e}")))?;
    let conn = status
        .config
        .ok_or_else(|| Status::internal("local Postgres cluster is not running"))?;
    Ok((infra, cluster_id, conn))
}

/// A [`DatabaseSetup`] for the physical database `cloud_name` on the cluster
/// `conn` describes.
fn database_setup<'a>(
    conn: &'a ConnConfig,
    cloud_name: &'a str,
    migrations: Option<&'a Migrations>,
    roles: Option<DatabaseRoles>,
) -> DatabaseSetup<'a> {
    DatabaseSetup {
        host: &conn.host,
        superuser_username: &conn.superuser.username,
        superuser_password: &conn.superuser.password,
        root_database: &conn.root_database,
        tls: conn.tls,
        cloud_name,
        migrations,
        roles,
    }
}

/// A database resolved on a running cluster, owning the strings a
/// [`DatabaseSetup`] borrows so callers can build one to migrate or inspect it.
pub(crate) struct ResolvedDb {
    conn: ConnConfig,
    cloud_name: String,
    migrations: Option<Migrations>,
    roles: Option<DatabaseRoles>,
}

impl ResolvedDb {
    pub(crate) fn setup(&self) -> DatabaseSetup<'_> {
        database_setup(
            &self.conn,
            &self.cloud_name,
            self.migrations.as_ref(),
            self.roles.clone(),
        )
    }
}

/// Ensures the app's cluster is running and the database for `db_name` exists
/// and is migrated, as a service connecting to it finds it: what a client that
/// reads and writes the app's tables needs.
pub(crate) async fn provisioned_database(
    workspaces: &workspace::Registry,
    app_root: &Path,
    meta: &AppProto,
    db_name: &str,
    namespace: Option<&str>,
) -> Result<ResolvedDb, Status> {
    let started = start_in_session(workspaces, app_root, namespace, db_name)
        .await
        .transpose()?
        .is_some();
    let (infra, cluster_id, conn) = ensure_cluster(app_root, namespace).await?;
    let resolved = ResolvedDb {
        cloud_name: cloud_database_name(infra.postgres().meta(), &cluster_id, db_name),
        migrations: migrations_for(meta, db_name),
        roles: DatabaseRoles::for_driver(infra.postgres().meta(), db_name),
        conn,
    };
    if !started {
        infra
            .provision_database(&resolved.setup())
            .await
            .map_err(|e| Status::internal(format!("provision database {db_name:?}: {e}")))?;
    }
    Ok(resolved)
}

/// Ensures database `db`'s shadow exists, returning its physical name: an
/// empty database beside it on the cluster, made the first time it is asked
/// for, which Encore never migrates and grants no service, for a tool that
/// migrates a database of its own to work out a migration (Prisma Migrate's
/// `migrate dev`). Encore v1's `--shadow` database. The superuser owns it, as
/// it is reached through the proxy as the superuser. Refused where that name
/// is another of the app's databases' (`orders_shadow`, beside `orders`, on a
/// cluster that keeps databases' own names): a tool would reset it.
pub(crate) async fn ensure_shadow_database(
    app_root: &Path,
    secrets: &secrets::SecretManager,
    meta: &AppProto,
    namespace: Option<&str>,
    db: &str,
) -> Result<String, Status> {
    let (infra, cluster_id, conn) = ensure_cluster(app_root, namespace).await?;
    // Databases bound to a server of their own are not on the cluster.
    let bound: BTreeSet<String> = remapped_databases(app_root, secrets)?.into_keys().collect();
    let shadow = shadow_database_name(infra.postgres().meta(), &cluster_id, meta, &bound, db)?;
    ensure_database(&database_setup(&conn, &shadow, None, None))
        .await
        .map_err(|e| {
            Status::internal(format!("failed to create shadow database for {db:?}: {e}"))
        })?;
    Ok(shadow)
}

/// The physical name of database `db`'s shadow on cluster `cluster_id`,
/// shortened as its own name would be to fit Postgres' identifiers, unless
/// it is another of the app's databases' on the cluster, which those in
/// `bound`, on servers of their own, are not (see [`ensure_shadow_database`]).
fn shadow_database_name(
    driver: infra::postgres::DriverMeta,
    cluster_id: &ClusterId,
    meta: &AppProto,
    bound: &BTreeSet<String>,
    db: &str,
) -> Result<String, Status> {
    const SUFFIX: &str = "_shadow";
    let base = infra::postgres::shorten_bytes(
        &cloud_database_name(driver, cluster_id, db),
        infra::postgres::MAX_DB_IDENT - SUFFIX.len(),
    );
    let shadow = format!("{base}{SUFFIX}");
    match database_names(meta)
        .into_iter()
        .filter(|other| !bound.contains(other))
        .find(|other| cloud_database_name(driver, cluster_id, other) == shadow)
    {
        Some(taken) => Err(Status::failed_precondition(format!(
            "shadow database name {shadow:?} for {db:?} conflicts with database {taken:?}; \
             rename one of them to use a shadow database"
        ))),
        None => Ok(shadow),
    }
}

/// Ensures the app's cluster is running and the physical database for `db_name`
/// exists (creating it if missing, without applying migrations), returning the
/// connection details needed to migrate or inspect it.
async fn ensure_database_for(
    app_root: &Path,
    meta: &AppProto,
    db_name: &str,
    namespace: Option<&str>,
) -> Result<ResolvedDb, Status> {
    let (infra, cluster_id, conn) = ensure_cluster(app_root, namespace).await?;
    let cloud_name = cloud_database_name(infra.postgres().meta(), &cluster_id, db_name);
    let migrations = migrations_for(meta, db_name);

    // Create the physical database if it does not exist yet; migration ops below
    // need it to exist but should not implicitly migrate it up.
    let roles = DatabaseRoles::for_driver(infra.postgres().meta(), db_name);
    ensure_database(&database_setup(&conn, &cloud_name, None, roles.clone()))
        .await
        .map_err(|e| Status::internal(format!("create database {db_name:?}: {e}")))?;

    Ok(ResolvedDb {
        conn,
        cloud_name,
        migrations,
        roles,
    })
}

/// Renders `Data` as protojson using the generated `FileDescriptorSet`, so we
/// don't have to compile serde impls into the metadata types.
pub(crate) fn meta_to_json(meta: &encore_lib::metapb::Data) -> anyhow::Result<Vec<u8>> {
    use prost::Message as _;
    use prost_reflect::{DescriptorPool, DynamicMessage};

    let pool =
        DescriptorPool::decode(encore_lib::FILE_DESCRIPTOR_SET).context("load descriptor pool")?;
    let descriptor = pool
        .get_message_by_name("encore.parser.meta.v2.Data")
        .context("Data message descriptor not found")?;
    let dynamic = DynamicMessage::decode(descriptor, meta.encode_to_vec().as_slice())
        .context("decode Data into a dynamic message")?;
    serde_json::to_vec_pretty(&dynamic).context("serialize Data as json")
}

/// Serves the daemon on the given unix socket until either the process is
/// interrupted or the socket is removed (or replaced by a different socket).
///
/// On startup any stale socket at `socket_path` is removed so that a new daemon
/// can take over listening.
pub async fn serve(socket_path: &Path) -> anyhow::Result<()> {
    // Which build this is is taken now, before a rebuild can replace the
    // executable it was started from: the CLI restarts a daemon on another.
    identity::Identity::current();

    // Whoever can connect to the socket acts as this user, and ENCORE_HOME may
    // put it anywhere: its directory is the owner's alone before it is bound,
    // so no one else can reach it while bind_private restricts it.
    if let Some(dir) = socket_path.parent() {
        encore_os::ipc::create_private_dir(dir)
            .with_context(|| format!("create socket dir {}", dir.display()))?;
    }

    // Takes over from a stale socket, and lets only the owner connect.
    let listener = UnixListener::bind_private(socket_path)
        .with_context(|| format!("listen on socket {}", socket_path.display()))?;
    let socket_identity =
        SocketIdentity::read(socket_path).context("read daemon socket identity")?;
    tracing::info!(socket = %socket_path.display(), "serving daemon");

    let incoming = ipc::Incoming(listener);

    // Before anything is started: what a killed daemon left running may hold
    // the ports this one is about to use. The socket is bound already, so a
    // client starting this daemon finds it and waits.
    #[cfg(unix)]
    guard_processes().await;
    #[cfg(windows)]
    set_ctrl_break_helper();

    // Process log files left by daemons that did not stop their runs.
    tokio::task::spawn_blocking(run::logs::sweep_stale);

    // The new versions of components an upgrade of Encore left at older ones,
    // and the daily prune: in the background, so nothing here waits on them.
    crate::components::maintain(crate::components::Installer::global());

    // Open the management database (tracks apps + infra namespaces). Tracking is
    // best-effort: a failure here is logged but does not stop the daemon.
    let store = match daemon_db_path() {
        Ok(path) => match store::DaemonStore::open(&path).await {
            Ok(store) => Some(Arc::new(store)),
            Err(e) => {
                tracing::warn!(error = %e, "failed to open management database; app tracking disabled");
                None
            }
        },
        Err(e) => {
            tracing::warn!(error = %e, "could not determine management database path; app tracking disabled");
            None
        }
    };

    // Which app a checkout is, is remembered there. Without it an app is
    // whatever it looks like each time it is asked about.
    if let Some(store) = &store {
        app_registry::install(store.clone());
        // So are the infra namespaces of each, and what each was forked from.
        // A fork a daemon didn't finish is undone before anything uses it.
        let namespaces = namespaces::Namespaces::new(
            store.clone(),
            namespaces::Places::standard(),
            infra::redis::RedisServers::global(),
        );
        namespaces
            .recover(&infra::postgres::NativeDriver::new())
            .await;
        namespaces::install(namespaces);
    }

    // Start the daemon-wide database proxy that backs the `db` commands. It
    // routes connections to clusters the `db` handlers register on demand.
    let registry = Arc::new(ClusterRegistry::default());
    let (proxy_listener, proxy_port) = bind_db_proxy().await?;
    tracing::info!(port = proxy_port, "serving database proxy");
    let proxy_cancel = CancellationToken::new();
    let proxy_task = tokio::spawn(proxy::serve(
        proxy_listener,
        RegistryBouncer {
            registry: registry.clone(),
        },
        proxy_cancel.clone(),
    ));

    // Token the service's in-flight runs observe: cancelling it stops the
    // running apps so their (open-ended) output streams end and tonic's graceful
    // shutdown can complete instead of hanging on a running app.
    let run_shutdown = CancellationToken::new();

    // Stop the Postgres clusters nothing has had a connection to for a while.
    // Whatever next needs one starts it again.
    tokio::spawn(infra::postgres::usage::reap(
        infra::postgres::usage::ClusterUsage::global(),
        run_shutdown.clone(),
    ));
    // Likewise the ClickHouse servers.
    tokio::spawn(infra::clickhouse::servers::reap(
        infra::clickhouse::servers::ClickHouseServers::global(),
        run_shutdown.clone(),
    ));

    // Start the dev dashboard; a bind failure fails daemon startup. Its server
    // is torn down together with the daemon via `dash_shutdown`.
    let dash_shutdown = CancellationToken::new();
    let (dashboard, dashboard_listener) = dash::Dashboard::bind(dash_shutdown.clone()).await?;

    // Shut down when interrupted or when the socket is removed.
    let socket_path = socket_path.to_path_buf();
    let run_shutdown_signal = run_shutdown.clone();
    let shutdown = async move {
        tokio::select! {
            _ = wait_for_socket_removal(&socket_path, socket_identity) => {
                // The socket has been removed or replaced by a newer daemon
                // taking over. Don't touch it on the way out: it's either
                // already gone or now owned by the successor daemon. Removing
                // it here would delete the successor's socket and break the
                // handoff.
                tracing::info!("daemon socket removed, shutting down");
            }
            result = encore_os::signal::shutdown_signal() => {
                match result {
                    Ok(()) => tracing::info!("received shutdown signal, shutting down"),
                    Err(error) => tracing::error!(
                        %error,
                        "shutdown signal handler failed, shutting down"
                    ),
                }
                // The socket is still ours; clean it up on graceful exit,
                // with the directory it was moved to, if it was.
                let _ = encore_os::ipc::remove_socket(&socket_path);
            }
        }

        // Stop any running apps so their streams end and graceful shutdown can
        // proceed; without this, tonic waits forever on the attached clients'
        // open streams.
        run_shutdown_signal.cancel();

        // Stop the dev dashboard server alongside the daemon.
        dash_shutdown.cancel();

        // Safety net: if a long-lived stream doesn't drain promptly (e.g. an app
        // that ignores its graceful-shutdown deadline), force the exit so the
        // daemon never hangs on a signal.
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            tracing::warn!("graceful shutdown timed out; forcing exit");
            std::process::exit(0);
        });
    };

    let dashboard_addr = dashboard.addr();
    let reports_shutdown = run_shutdown.clone();
    let service = DaemonService::with_proxy_and_store(registry, proxy_port, store)
        .with_dashboard(dashboard)
        .with_shutdown_token(run_shutdown.clone())
        .with_cloud_secrets(VERSION.as_str(), run_shutdown);

    // The daemon's API, served twice from the one set of handlers: here on
    // the local socket beside the SDK core's orchestration streams, and over
    // HTTP beside the dashboard, for a browser.
    let api = api::Api::new(service.clone(), app_registry::installed().cloned())
        .with_object_urls(api::signed::ObjectUrls::persistent());
    // Follow the bug reports filed from this machine to their fixes.
    if let Some(reports) = api.bug_reports() {
        tokio::spawn(bug_reports::poll(reports.clone(), reports_shutdown));
    }
    let http = {
        let guard = api::web::Guard::new(dashboard_addr, &api::web::extra_origins());
        api.serve_http_at(dashboard_addr);
        api::web::routes(&api, guard)
    };
    dashboard_listener.serve(http);

    let legacy = tonic::service::Routes::new(DaemonServer::new(service));
    let result = Server::builder()
        .add_routes(api::local_routes(legacy, &api))
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await
        .context("serve daemon");

    // Stop the database proxy on the way out.
    proxy_cancel.cancel();
    let _ = proxy_task.await;
    // The ClickHouse servers are the daemon's children: they go with it.
    infra::clickhouse::servers::ClickHouseServers::global()
        .stop_all()
        .await;
    result?;
    Ok(())
}

/// Binds the daemon-wide database proxy listener, preferring
/// [`DEFAULT_DB_PROXY_PORT`] and falling back to an OS-assigned port when it is
/// already in use (e.g. another daemon). Returns the listener and its port.
async fn bind_db_proxy() -> anyhow::Result<(TcpListener, u16)> {
    let listener = match TcpListener::bind(("127.0.0.1", DEFAULT_DB_PROXY_PORT)).await {
        Ok(listener) => listener,
        Err(_) => TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("bind database proxy")?,
    };
    let port = listener
        .local_addr()
        .context("resolve database proxy address")?
        .port();
    Ok((listener, port))
}

/// Polls the unix socket and resolves once it is removed or replaced by a
/// different filesystem identity (mirroring the behaviour of the Go daemon).
async fn wait_for_socket_removal(socket_path: &Path, original: SocketIdentity) {
    let mut errs = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        match SocketIdentity::read(socket_path) {
            Ok(current) => {
                if current != original {
                    return;
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Socket was removed.
                return;
            }
            Err(_) => {
                errs += 1;
                if errs >= 3 {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

/// Connects to a running daemon listening on the given unix socket.
pub async fn connect(socket_path: &Path) -> anyhow::Result<Client> {
    let path = socket_path.to_path_buf();
    // The URI is ignored by the custom connector but is required by tonic.
    let channel = Endpoint::try_from("http://[::]:0")?
        .connect_with_connector(service_fn(move |_: Uri| {
            let path = path.clone();
            async move {
                let stream = UnixStream::connect(path).await?;
                Ok::<_, io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        }))
        .await
        .with_context(|| format!("connect to daemon at {}", socket_path.display()))?;
    Ok(DaemonClient::new(channel))
}

#[cfg(test)]
mod tests {
    use super::{
        APP_ROOT_ENV, FileStore, Store, app_environment, apply_declared_versioning, bucket_names,
        ensure_bucket_declared, meta_dotenv, meta_to_json, refuse_remapped, remapped_databases,
        reset_targets, resolve_dotenv, shadow_database_name, with_dotenv,
    };
    use encore_infra_emu::gcs::BaseUrl;
    use encore_lib::metapb::{
        Bucket as MetaBucket, Data, Resources, Service, SqlDatabase as MetaSqlDatabase,
    };
    use encore_parser::AppProto;
    use std::collections::BTreeSet;

    #[test]
    fn encore_root_is_the_app_root() {
        let dir = std::path::Path::new("/apps/one");
        let env = app_environment(dir, &["PATH=/usr/bin".to_string()]);

        assert_eq!(env[APP_ROOT_ENV], "/apps/one");
        assert_eq!(env["PATH"], "/usr/bin");
    }

    #[test]
    fn encore_root_beats_a_stale_value_from_the_client() {
        // It states where the app is — a fact, not a preference. A leftover
        // value from another app's shell would build paths into the wrong tree.
        let dir = std::path::Path::new("/apps/one");
        let env = app_environment(
            dir,
            &[format!("{APP_ROOT_ENV}=/from/client"), "A=b".to_string()],
        );

        assert_eq!(env[APP_ROOT_ENV], "/apps/one");
        assert_eq!(env["A"], "b");
    }

    #[test]
    fn the_clients_environment_beats_what_dotenv_files_set() {
        let dotenv = |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let env = dotenv(&[("PORT", "1"), ("PATH", "/usr/bin")]);
        let merged = with_dotenv(Some(&env), dotenv(&[("PORT", "2"), ("LOG", "debug")])).unwrap();
        assert_eq!(
            merged,
            dotenv(&[("LOG", "debug"), ("PATH", "/usr/bin"), ("PORT", "1")])
        );

        // Inheriting with nothing to add stays inheriting.
        assert_eq!(with_dotenv(None, Default::default()), None);
        // With something to add, the daemon's own environment is the base.
        let inherited = with_dotenv(None, dotenv(&[("ENCORE_TEST_ONLY_VAR", "x")])).unwrap();
        assert_eq!(inherited["ENCORE_TEST_ONLY_VAR"], "x");
        assert!(inherited.len() > 1 || std::env::vars().next().is_none());
    }

    #[test]
    fn a_service_starts_with_the_apps_dotenv_values_and_its_own_over_them() {
        use encore_lib::metapb::{DotEnvVar, ServiceDef};
        let var = |name: &str, value: &str| DotEnvVar {
            name: name.to_string(),
            value: value.to_string(),
            ..Default::default()
        };
        let service = |name: &str, dotenv: Vec<DotEnvVar>| {
            (
                name.to_string(),
                Service {
                    name: name.to_string(),
                    def: Some(ServiceDef {
                        dotenv,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
        };
        let meta = Data {
            resources: Some(Resources {
                dotenv: vec![var("LOG_LEVEL", "info"), var("REGION", "eu")],
                services: [
                    service("billing", vec![var("LOG_LEVEL", "debug")]),
                    service("users", vec![var("USERS", "1")]),
                ]
                .into_iter()
                .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let pairs =
            |pairs: &[(&str, &str)]| -> std::collections::BTreeMap<String, encore_lib::dotenv::Value> {
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), (*v).into()))
                    .collect()
            };

        assert_eq!(
            meta_dotenv(Some(&meta), Some("billing")),
            pairs(&[("LOG_LEVEL", "debug"), ("REGION", "eu")])
        );
        // A frontend: the app root's alone.
        assert_eq!(
            meta_dotenv(Some(&meta), None),
            pairs(&[("LOG_LEVEL", "info"), ("REGION", "eu")])
        );
        assert_eq!(meta_dotenv(None, Some("billing")), pairs(&[]));
    }

    #[test]
    fn a_dotenv_value_reads_the_secrets_the_run_gives_its_service() {
        use encore_lib::dotenv::{Part, Value};
        use encore_lib::metapb::{Secret, secret};
        use encore_lib::secrets_user::UserSecrets;
        let meta = Data {
            resources: Some(Resources {
                secrets: [(
                    "billing.Key".to_string(),
                    Secret {
                        name: "Key".into(),
                        scope: Some(secret::Scope::Local(secret::ServiceScope {
                            service: "billing".into(),
                        })),
                        ..Default::default()
                    },
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let secrets = UserSecrets {
            shared: [("Key".to_string(), "shared".to_string())].into(),
            services: [(
                "billing".to_string(),
                [("Key".to_string(), "billing's".to_string())].into(),
            )]
            .into(),
        };
        let dotenv = || {
            std::collections::BTreeMap::from([
                ("PLAIN".to_string(), Value::from("text")),
                (
                    "URL".to_string(),
                    Value::from_parts([Part::Text("k=".into()), Part::Secret("Key".into())]),
                ),
                (
                    "OTHER".to_string(),
                    Value::from_parts([Part::Secret("Unset".into())]),
                ),
            ])
        };
        let left_out = vec![("OTHER".to_string(), "Unset".to_string())];

        // A service's own secret of the name, else the app's.
        let (env, missing) = resolve_dotenv(Some(&meta), Some("billing"), dotenv(), Some(&secrets));
        assert_eq!(env["URL"], "k=billing's");
        assert_eq!(env["PLAIN"], "text");
        assert_eq!(missing, left_out);
        let (env, _) = resolve_dotenv(Some(&meta), Some("users"), dotenv(), Some(&secrets));
        assert_eq!(env["URL"], "k=shared");

        // A process that is no service's gets none.
        let (env, missing) = resolve_dotenv(Some(&meta), None, dotenv(), Some(&secrets));
        assert_eq!(env.keys().collect::<Vec<_>>(), ["PLAIN"]);
        assert_eq!(missing.len(), 2);
    }

    /// Builds an `AppProto` declaring the given buckets.
    fn meta_with_buckets(names: &[&str]) -> AppProto {
        let buckets = names
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    MetaBucket {
                        name: n.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        AppProto {
            data: Data {
                resources: Some(Resources {
                    buckets,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Builds an `AppProto` declaring the given SQL databases.
    fn meta_with_dbs(names: &[&str]) -> AppProto {
        let sql_databases = names
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    MetaSqlDatabase {
                        name: n.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        AppProto {
            data: Data {
                resources: Some(Resources {
                    sql_databases,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A shadow is never another database: on a cluster that keeps
    /// databases' own names, `orders`' would be `orders_shadow`'s.
    #[test]
    fn a_shadow_that_would_be_another_database_is_refused() {
        use crate::daemon::infra::postgres::{ClusterId, ClusterType, DriverMeta};
        let meta = meta_with_dbs(&["orders", "orders_shadow"]);
        let id = ClusterId::new("myapp", ClusterType::Run);
        let isolated = DriverMeta {
            cluster_isolation: true,
        };
        let none = BTreeSet::new();
        let err = shadow_database_name(isolated, &id, &meta, &none, "orders").unwrap_err();
        assert!(err.message().contains("orders_shadow"), "{err:?}");
        assert_eq!(
            shadow_database_name(isolated, &id, &meta, &none, "orders_shadow").unwrap(),
            "orders_shadow_shadow"
        );
        let shared = DriverMeta {
            cluster_isolation: false,
        };
        let shadow = shadow_database_name(shared, &id, &meta, &none, "orders").unwrap();
        assert!(shadow.ends_with("_shadow"), "{shadow}");

        // One on a server of its own takes no name on the cluster.
        let bound = BTreeSet::from(["orders_shadow".to_string()]);
        assert_eq!(
            shadow_database_name(isolated, &id, &meta, &bound, "orders").unwrap(),
            "orders_shadow"
        );
    }

    /// A shadow's name fits Postgres' identifiers, whose longer names it
    /// would cut back to its database's own.
    #[test]
    fn a_shadow_of_a_long_name_fits_an_identifier() {
        use crate::daemon::infra::postgres::{ClusterId, ClusterType, DriverMeta, MAX_DB_IDENT};
        let long = "d".repeat(MAX_DB_IDENT);
        let meta = meta_with_dbs(&[&long]);
        let id = ClusterId::new("myapp", ClusterType::Run);
        let isolated = DriverMeta {
            cluster_isolation: true,
        };
        let shadow = shadow_database_name(isolated, &id, &meta, &BTreeSet::new(), &long).unwrap();
        assert!(shadow.len() <= MAX_DB_IDENT, "{shadow}");
        assert!(shadow.ends_with("_shadow"), "{shadow}");
        assert_ne!(&shadow[..MAX_DB_IDENT.min(shadow.len())], long);

        // In bytes, as Postgres counts, whatever the name is spelled with.
        for wide in [
            format!("{}é", "d".repeat(MAX_DB_IDENT - 9)),
            "é".repeat(MAX_DB_IDENT / 2),
        ] {
            let meta = meta_with_dbs(&[&wide]);
            let shadow =
                shadow_database_name(isolated, &id, &meta, &BTreeSet::new(), &wide).unwrap();
            assert!(shadow.len() <= MAX_DB_IDENT, "{shadow}");
        }
    }

    #[test]
    fn resetting_all_takes_every_declared_database() {
        let meta = meta_with_dbs(&["users", "orders"]);
        assert_eq!(
            reset_targets(&meta, &[], true).unwrap(),
            ["orders", "users"]
        );
        // An app with no databases has nothing to reset, which is not an error.
        assert!(
            reset_targets(&AppProto::default(), &[], true)
                .unwrap()
                .is_empty()
        );
    }

    /// A name the app does not declare is far more likely a typo than a database
    /// worth creating, and resetting the wrong one loses data.
    #[test]
    fn resetting_an_undeclared_database_is_refused() {
        let meta = meta_with_dbs(&["users"]);
        let err = reset_targets(&meta, &[String::from("userz")], false).unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        assert!(err.message().contains("userz"), "{}", err.message());
    }

    /// Naming nothing must not be read as "all", and `--all` alongside names
    /// leaves it unclear which was meant.
    #[test]
    fn resetting_needs_a_name_or_all_but_not_both() {
        let meta = meta_with_dbs(&["users"]);
        let named = [String::from("users")];
        for (requested, all) in [(&[][..], false), (&named[..], true)] {
            let err = reset_targets(&meta, requested, all).unwrap_err();
            assert_eq!(err.code(), tonic::Code::InvalidArgument, "{err:?}");
        }
    }

    /// The empty name means "any database" to [`resolve_db_name`]; here it must
    /// not, or `-d ""` would drop whichever one happens to sort first.
    #[test]
    fn resetting_never_picks_a_database_for_the_caller() {
        let meta = meta_with_dbs(&["users"]);
        for name in ["", "_any_"] {
            let err = reset_targets(&meta, &[name.to_owned()], false).unwrap_err();
            assert_eq!(err.code(), tonic::Code::NotFound, "{name:?}: {err:?}");
        }
    }

    /// Naming one twice resets it once, so the report back does not repeat it.
    #[test]
    fn a_database_named_twice_is_reset_once() {
        let meta = meta_with_dbs(&["users", "orders"]);
        let requested = ["orders", "users", "orders"].map(String::from);
        assert_eq!(
            reset_targets(&meta, &requested, false).unwrap(),
            ["orders", "users"]
        );
    }

    /// A database `[resources.postgres]` remaps is refused, said to be on the
    /// server it is remapped to, which is named without its password. One
    /// it doesn't is not.
    #[test]
    fn a_remapped_database_is_refused_and_said_to_be_on_its_server() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".encore")).unwrap();
        std::fs::write(
            dir.path().join(".encore/settings.toml"),
            r#"
[resources.postgres]
users = "postgres://db.example.com:5432/users_prod?user=app&password=$USERS_PASSWORD"
billing = "postgres://db.example.com/billing"
"#,
        )
        .unwrap();

        let secrets = crate::daemon::secrets::SecretManager::offline();
        assert_eq!(
            remapped_databases(dir.path(), &secrets).unwrap(),
            [
                ("billing", "postgres://postgres@db.example.com/billing"),
                ("users", "postgres://app@db.example.com:5432/users_prod"),
            ]
            .map(|(db, server)| {
                let by = "[resources.postgres] in the app's settings";
                (
                    db.to_string(),
                    crate::daemon::Remapped {
                        server: server.to_string(),
                        by,
                    },
                )
            })
            .into(),
        );
        let refused = refuse_remapped(dir.path(), &secrets, "users").unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            refused.message(),
            "database \"users\" is remapped to postgres://app@db.example.com:5432/users_prod \
             by [resources.postgres] in the app's settings; Encore does not manage it, so \
             connect to it directly"
        );
        refuse_remapped(dir.path(), &secrets, "orders").unwrap();
    }

    /// A database the app's team points elsewhere for Local on Encore Cloud
    /// is refused as a remapped one is, said to be on its server, which is
    /// named without its password. `[resources.postgres]` in the settings wins
    /// over it.
    #[test]
    fn a_database_pointed_elsewhere_on_encore_cloud_is_refused_as_a_remapped_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), r#"{"id": "shop"}"#).unwrap();
        std::fs::create_dir(dir.path().join(".encore")).unwrap();
        std::fs::write(
            dir.path().join(".encore/settings.toml"),
            "[resources.postgres]\nbilling = \"postgres://mine.example.com/billing\"\n",
        )
        .unwrap();
        let secrets = crate::daemon::secrets::SecretManager::offline();
        let connection_string = |db: &str| {
            format!(r#"{{"connection_string": "postgresql://app:hunter2@team.example.com/{db}"}}"#)
        };
        secrets.store_values(
            "shop",
            [
                ("sqldb::users", connection_string("users")),
                ("sqldb::billing", connection_string("billing")),
            ],
        );

        let refused = refuse_remapped(dir.path(), &secrets, "users").unwrap_err();
        assert_eq!(refused.code(), tonic::Code::FailedPrecondition);
        assert_eq!(
            refused.message(),
            "database \"users\" is remapped to postgres://app@team.example.com:5432/users by \
             the app's external databases for Local on the Encore Platform; Encore does not manage it, \
             so connect to it directly"
        );
        let billing = refuse_remapped(dir.path(), &secrets, "billing").unwrap_err();
        assert!(
            billing.message().contains("mine.example.com"),
            "{}",
            billing.message()
        );
        refuse_remapped(dir.path(), &secrets, "orders").unwrap();
    }

    /// Remaps that don't parse can't say a database is not remapped, so a
    /// command on any database is refused, as `encore run` refuses them,
    /// even where the database's own remap is fine.
    #[test]
    fn a_database_is_refused_when_the_remaps_do_not_parse() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".encore")).unwrap();
        std::fs::write(
            dir.path().join(".encore/settings.toml"),
            r#"
[resources.postgres]
users = "postgres://db.example.com:5432/users_prod?user=app"

[resources.objects]
images = "ftp://images"
"#,
        )
        .unwrap();

        for db in ["users", "orders"] {
            let refused = refuse_remapped(
                dir.path(),
                &crate::daemon::secrets::SecretManager::offline(),
                db,
            )
            .unwrap_err();
            assert_eq!(refused.code(), tonic::Code::InvalidArgument, "{db}");
            assert!(
                refused.message().starts_with("resource config: "),
                "{db}: {}",
                refused.message()
            );
        }
    }

    #[test]
    fn bucket_names_are_sorted() {
        let meta = meta_with_buckets(&["images", "avatars"]);
        assert_eq!(bucket_names(&meta), ["avatars", "images"]);
        assert!(bucket_names(&AppProto::default()).is_empty());
    }

    #[tokio::test]
    async fn the_daemon_keeps_versions_as_a_bucket_is_declared() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        let mut meta = meta_with_buckets(&["images", "plain"]);
        if let Some(r) = meta.data.resources.as_mut() {
            r.buckets.get_mut("images").unwrap().versioned = true;
        }
        for bucket in ["images", "plain"] {
            apply_declared_versioning(&store, &meta, bucket)
                .await
                .unwrap();
        }
        let versioning = |bucket| {
            let store = &store;
            async move {
                store
                    .get_bucket_meta(&BaseUrl::none(), bucket)
                    .await
                    .unwrap()
                    .and_then(|b| b.versioning)
                    .map(|v| v.enabled)
            }
        };
        assert_eq!(versioning("images").await, Some(true));
        assert_eq!(versioning("plain").await, Some(false));
    }

    #[test]
    fn ensure_bucket_declared_validates_against_metadata() {
        let meta = meta_with_buckets(&["images"]);
        assert!(ensure_bucket_declared(&meta, "images").is_ok());
        // An unknown bucket is rejected, as is an empty name.
        assert_eq!(
            ensure_bucket_declared(&meta, "missing").unwrap_err().code(),
            tonic::Code::NotFound
        );
        assert_eq!(
            ensure_bucket_declared(&meta, "").unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }

    /// `meta_to_json` renders Data as protojson via the generated descriptor
    /// set (camelCase field names, nested resource maps).
    #[test]
    fn renders_data_as_protojson() {
        let meta = Data {
            resources: Some(Resources {
                services: [(
                    "users".to_string(),
                    Service {
                        name: "users".to_string(),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            }),
            ..Default::default()
        };

        let json = String::from_utf8(meta_to_json(&meta).expect("render json")).unwrap();
        assert!(json.contains("\"services\""), "json: {json}");
        assert!(json.contains("\"users\""), "json: {json}");
    }
}
