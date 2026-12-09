//! Building service units and the default service readier.
//!
//! A local service is run as an [`encore_procmgr`] [`Unit`]: [`build_service_unit`]
//! turns a service's name, listen address, and `run` command into one. Until
//! every service ships a `run` in its `encore.service.json`, a service without a
//! command falls back to the stand-in `encore serve-stub` process — a minimal
//! HTTP server ([`serve_stub`]) that answers every request with `200 OK`, which
//! is enough for the run's reverse proxy to route to it and for readiness polling
//! to succeed.
//!
//! [`ManagerReadier`] is the default [`ServiceReadier`]: it starts a unit through
//! the manager and waits until it accepts connections.
//!
//! A service hosting a gateway is that gateway's Gateway Program
//! (`encore_gateway::program`). It is started as any service is, on the
//! address the run gave it, and is told to serve its gateway there with
//! [`GATEWAY_LISTEN_ENV`]; its runtime config hosts the gateway, with the
//! routes and CORS the daemon's own gateways would serve it with.

use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use encore_lib::toolchain::{ts_api_runtime_path, ts_gateway_runtime_path, ts_runtime_path};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::proc::ReservedPort;
use super::runtime_config::{
    ClickHouseDatabaseConn, EnvDesc, ObjectStorageConfig, RuntimeConfigGenerator, SqlDatabaseConn,
};
use super::state::{ServiceReadier, localhost_upstream};
use super::strategy::Launch;
use crate::daemon::infra::postgres::DEFAULT_SUPERUSER_PASSWORD;
use encore_lib::runtimepb::Gateway;
use encore_lib::settings::ResourceBindings;
use encore_parser::AppProto;
use encore_procmgr::{
    CommandSpec, ExecError, InstanceId, Manager, ManagerError, Probe, Readiness, RestartPolicy,
    Running, StartContext, Unit, UnitExecutor, UnitName, spawn_supervised,
};
use encore_runtime_proxy::{ResolveError, Upstream};

/// The environment variable carrying the address the service should listen on.
pub const LISTEN_ADDR_ENV: &str = "ENCORE_LISTEN_ADDR";
/// The environment variable carrying the port of [`LISTEN_ADDR_ENV`] — the
/// de-facto convention, for servers and framework tooling that read no Encore
/// variables. Tools that ignore it (e.g. vite) take the
/// [`PORT_PLACEHOLDER`](super::frontend::PORT_PLACEHOLDER) in their command
/// instead.
pub const PORT_ENV: &str = "PORT";
/// The environment variable carrying the name of the service being run.
pub const SERVICE_ENV: &str = "ENCORE_SERVICE";
/// The environment variable carrying the name of the Worker a process runs,
/// within its service (parser ADR 0014). Unset for a service's main process.
pub const WORKER_ENV: &str = "ENCORE_WORKER";
/// The prefix of a Worker's unit name: `worker:<service>.<worker>`.
pub const WORKER_UNIT_PREFIX: &str = "worker:";
/// How long a Worker's process must stay up to count as ready: it serves
/// nothing a probe could reach, so not exiting is all there is to check.
pub const WORKER_READY_AFTER: Duration = Duration::from_millis(250);

/// The unit name of `service`'s Worker `worker`.
pub fn worker_unit(service: &str, worker: &str) -> String {
    format!(
        "{WORKER_UNIT_PREFIX}{}",
        encore_parser::ir::Worker::id(service, worker)
    )
}

/// Which Worker of its service a process runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WorkerProcess {
    pub name: String,
}

/// The environment variable carrying the runtime config, encoded as
/// [`encore_runtimecfg::encoding::encode_env_value`] does.
pub const RUNTIME_CONFIG_ENV: &str = "ENCORE_RUNTIME_CONFIG";

/// The environment variable that tells a process it is a test session's:
/// the SDK core's `test_data::SESSION_ENV`.
pub const TEST_SESSION_ENV: &str = "ENCORE_TEST_SESSION";
/// The environment variable telling a Gateway Program where to serve its
/// gateway: `tcp:<the service's address>`, where the run proxy sends it the
/// gateway's requests.
pub const GATEWAY_LISTEN_ENV: &str = encore_gateway::program::LISTEN_ENV;

/// How long to wait for an on-demand service to start accepting connections.
/// `None` waits indefinitely; the run's cancellation token still abandons the
/// wait on teardown.
const READY_TIMEOUT: Option<Duration> = None;
/// The pause between attempts to connect to a service that is starting.
const READY_INTERVAL: Duration = Duration::from_millis(50);

/// Everything needed to build a service [`Unit`] executed by [`ServiceExec`].
pub(super) struct ServiceUnitConfig {
    /// The service name.
    pub name: String,
    /// The localhost address the service should listen on.
    pub addr: SocketAddr,
    /// How the service is launched (a stub falls back to `serve-stub`).
    pub launch: Launch,
    /// The directory to launch the command in (its root), if known.
    pub working_dir: Option<PathBuf>,
    /// The parsed application metadata, used to build the runtime config.
    pub meta: Arc<AppProto>,
    /// The environment descriptor for the runtime config.
    pub env: EnvDesc,
    /// The deployment id for the runtime config.
    pub deploy_id: String,
    /// The base URL of the run's reverse proxy, used for service discovery.
    pub proxy_base: String,
    /// The `host:port` of the run's database proxy. The service's SQL config
    /// points at it so its connections start the backing database on demand.
    pub db_proxy_base: String,
    /// The role the service connects to its databases as: its own (see
    /// [`crate::daemon::infra::postgres::roles`]), which the proxy dials the
    /// database as.
    pub sql_user: String,
    /// The URL of the run's ClickHouse proxy, which the service's ClickHouse
    /// config points at, if the run has one.
    pub clickhouse_url: Option<String>,
    /// The object-storage emulator endpoint, if the app uses buckets and the
    /// emulator has started.
    pub objects: Option<ObjectStorageConfig>,
    /// The local NSQ daemon address, if the app uses pubsub and the server has
    /// started.
    pub pubsub: Option<String>,
    /// The local Redis server, if the app uses caches and the server has
    /// started: its address, and the logical database each of the app's Redis
    /// databases is mounted as.
    pub cache: Option<super::resources::CacheOutput>,
    /// The local telemetry receiver's OTLP/gRPC endpoint, if it has started.
    /// The runtime config names it as the service's telemetry collector.
    pub telemetry_collector: Option<String>,
    /// Head sampling for the service's runtime config.
    pub head_sampling: encore_runtimecfg::sampling::Head,
    /// The routes the run hands its services.
    pub routes: Arc<encore_parser::routes::MetaRoutes>,
    /// Resource overrides re-mapping infrastructure resources to external
    /// providers (from the app's `[resources.*]` config).
    pub resource_bindings: Arc<ResourceBindings>,
    /// How the run resolves secret values — Encore Cloud's shared values with
    /// `secrets.user.toml` over them — asked afresh at each service start, the
    /// only source of secret values in a local run.
    pub secrets: Arc<crate::daemon::secrets::SecretsForRun>,
    /// The run's app config values, asked afresh at each service start, and
    /// the live file the service watches for new ones.
    pub configs: Arc<crate::daemon::config::ConfigsForRun>,
    /// Whether the service hosts a frontend (a `frontend` section in its
    /// `encore.service.json`). Frontend-hosting services additionally get
    /// `${port}` command substitution, since their dev servers are framework
    /// tooling reached directly by the browser.
    pub frontend: bool,
    /// Whether the service is written in Python, whose output is then
    /// written as it is printed (see [`unbuffered_python`]).
    pub python: bool,
    /// The gateway the service hosts, as its process is to serve it: its
    /// routes and CORS policy. `None` for a service hosting none.
    pub gateway: Option<Gateway>,
    /// The URL of each gateway the service is given, by name — its name on
    /// the app port — what the service's app metadata lists, as a deployed
    /// one's does: those its code names, and the one it hosts.
    pub gateway_urls: std::collections::BTreeMap<String, String>,
    /// The origins of each frontend the service is given, by name — its name
    /// on the app port, and its front: those its code names, and the one it
    /// hosts.
    pub frontend_origins: std::collections::BTreeMap<String, Vec<String>>,
    /// The Worker the process runs, for a Worker's unit: it then listens on
    /// nothing (`addr` is unused), its runtime config names the Worker, and
    /// it is ready once it has stayed up for [`WORKER_READY_AFTER`].
    pub worker: Option<WorkerProcess>,
    /// The runtime components its process loads (see
    /// [`crate::components::runtimes::for_service`]), installed before it
    /// starts if they aren't at hand.
    pub runtimes: Vec<&'static str>,
    /// How long its process may take to stop once told to: its Worker's
    /// `shutdown_timeout`, its runtime config's graceful shutdown. `None`
    /// keeps the default, as a main process always does.
    pub shutdown: Option<Duration>,
    /// The `before` and `after` of its `dev`, run around its process (see
    /// [`super::hooks`]).
    pub dev_hooks: encore_parser::ir::Hooks,
}

/// Builds the [`Unit`] for a service, executed by [`ServiceExec`].
///
/// The service does not depend on any infrastructure units: its runtime config
/// points SQL connections at the run's database proxy, which brings each database
/// up on demand on first connect. [`ServiceExec`] builds that config and launches
/// the service process. The unit never restarts on its own: a crashed service
/// stays down.
///
/// The one ordering edge is `after` the telemetry receiver: a service holds its
/// streaming trace-ingest connection open for its whole life, so the receiver
/// must outlive every service — started before them, and stopped only after
/// they have exited (flushing their final traces). `after` is ordering-only,
/// so a run without the receiver unit is unaffected.
pub(super) fn build_service_unit(cfg: ServiceUnitConfig) -> Unit {
    let exec = ServiceExec {
        service: cfg.name.clone(),
        addr: cfg.addr,
        launch: cfg.launch,
        meta: cfg.meta,
        env: cfg.env,
        deploy_id: cfg.deploy_id,
        proxy_base: cfg.proxy_base,
        db_proxy_base: cfg.db_proxy_base,
        sql_user: cfg.sql_user,
        clickhouse_url: cfg.clickhouse_url,
        objects: cfg.objects,
        pubsub: cfg.pubsub,
        cache: cfg.cache,
        telemetry_collector: cfg.telemetry_collector,
        head_sampling: cfg.head_sampling,
        routes: cfg.routes,
        resource_bindings: cfg.resource_bindings,
        secrets: cfg.secrets,
        configs: cfg.configs,
        started_with: Default::default(),
        started_databases: Default::default(),
        reserved: Default::default(),
        frontend: cfg.frontend,
        python: cfg.python,
        gateway: cfg.gateway,
        gateway_urls: cfg.gateway_urls,
        frontend_origins: cfg.frontend_origins,
        worker: cfg.worker.clone(),
        runtimes: cfg.runtimes.clone(),
        shutdown: cfg.shutdown,
    };
    let build = exec.launch.build().and_then(|argv| {
        let (program, args) = argv.split_first()?;
        let mut spec = CommandSpec::new(program.clone(), args.to_vec());
        spec.env.extend(exec.launch.env());
        Some(spec)
    });
    // A service is reached through the run's proxy, at the address it is
    // given. A hosted frontend's dev server is reached by the browser directly,
    // so it may listen on `localhost`, whichever loopback address that is.
    let probe = if cfg.frontend {
        super::frontend::loopback_probe(cfg.addr.port())
    } else {
        Probe::Tcp(cfg.addr)
    };
    let readiness = match &cfg.worker {
        // A Worker serves nothing a probe could reach.
        Some(_) => Readiness::alive(WORKER_READY_AFTER),
        None => Readiness {
            probe,
            timeout: READY_TIMEOUT,
            interval: READY_INTERVAL,
            // The port was picked for the service, and is its alone:
            // whatever else serves there is not the service, and would pass
            // for it.
            owned: true,
        },
    };
    let unit_name = match &cfg.worker {
        Some(worker) => worker_unit(&cfg.name, &worker.name),
        None => cfg.name.clone(),
    };
    let mut unit = Unit::with_exec(UnitName::from(unit_name.as_str()), Arc::new(exec));
    unit.working_dir = cfg.working_dir;
    unit.restart = RestartPolicy::Never;
    // The compile (if the launch has one) is the unit's build step, so the unit
    // reports building rather than starting while it runs and a compile error
    // fails the start before anything is spawned. Its `dev.before` runs ahead
    // of it, and its `dev.after` once its process is down.
    unit.exec_build = build;
    super::hooks::apply(&mut unit, &cfg.dev_hooks);
    // A service is active once it accepts connections, not once it is spawned.
    unit.readiness = Some(readiness);
    unit.dependencies
        .after
        .insert(UnitName::from(super::resources::TRACE_UNIT));
    unit
}

/// The [`UnitExecutor`] for a service: once its infrastructure dependencies are
/// active, it builds the service's `ENCORE_RUNTIME_CONFIG` from their resolved
/// outputs and launches the service process (supervised by procmgr). The process
/// is told where to listen via [`LISTEN_ADDR_ENV`] and `PORT`, and which service
/// it is via [`SERVICE_ENV`].
#[derive(Debug)]
pub(super) struct ServiceExec {
    service: String,
    addr: SocketAddr,
    launch: Launch,
    meta: Arc<AppProto>,
    env: EnvDesc,
    deploy_id: String,
    proxy_base: String,
    db_proxy_base: String,
    sql_user: String,
    clickhouse_url: Option<String>,
    objects: Option<ObjectStorageConfig>,
    pubsub: Option<String>,
    cache: Option<super::resources::CacheOutput>,
    telemetry_collector: Option<String>,
    head_sampling: encore_runtimecfg::sampling::Head,
    routes: Arc<encore_parser::routes::MetaRoutes>,
    resource_bindings: Arc<ResourceBindings>,
    secrets: Arc<crate::daemon::secrets::SecretsForRun>,
    configs: Arc<crate::daemon::config::ConfigsForRun>,
    /// The secret values its process was last started with: what tells the
    /// run that a value has changed under it since. `None` until it starts.
    started_with: std::sync::Mutex<Option<encore_lib::secrets_user::UserSecrets>>,
    /// Likewise the connection strings of the databases the app's team points
    /// elsewhere (see [`crate::daemon::external_databases`]).
    started_databases: std::sync::Mutex<Option<std::collections::BTreeMap<String, String>>>,
    /// The port of `addr`, kept from everything else until the process is
    /// about to start (see [`ReservedPort`]). Unset when the run keeps none
    /// for it: a Worker, which listens on nothing.
    reserved: std::sync::OnceLock<ReservedPort>,
    frontend: bool,
    python: bool,
    gateway: Option<Gateway>,
    gateway_urls: std::collections::BTreeMap<String, String>,
    frontend_origins: std::collections::BTreeMap<String, Vec<String>>,
    worker: Option<WorkerProcess>,
    runtimes: Vec<&'static str>,
    shutdown: Option<Duration>,
}

#[async_trait]
impl UnitExecutor for ServiceExec {
    async fn prepare(&self) {
        // The runtime it loads, installed first if it isn't at hand: what the
        // environment its process is started in names then resolves to it.
        // Not having it fails no start of its own: a process that loads no
        // SDK runs without it, and one that does says it is missing, as a
        // failed download does in the feed.
        if let Err(err) = crate::components::runtimes::ensure_all(&self.runtimes).await {
            tracing::warn!(service = %self.service, %err, "starting without its runtime");
        }
        // Last, with nothing slow left between here and its process: the
        // port is anyone's until the process binds it.
        self.release_port();
    }

    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        // A frontend-hosting service's dev server takes its port on the command
        // line as often as in the environment, so `${port}` is substituted first.
        let launch = match &self.launch {
            Launch::Command { argv, .. } if self.frontend => self
                .launch
                .with_argv(super::frontend::substitute_port(argv, self.addr.port())),
            other => other.clone(),
        };
        let (program, args) = service_command(&launch);
        let mut spec = CommandSpec::new(program, args);
        // The launch's own environment first, so nothing below can be shadowed by
        // a strategy: `ENCORE_RUNTIME_CONFIG` and the listen address are the run's
        // to set.
        spec.env.extend(launch.env());
        spec.env.extend(self.run_env());
        // Resolved once, and kept: what this process has, whatever the values
        // are later (see `started_secrets`).
        let secrets = self.secrets.current();
        let databases = self.secrets.external_databases();
        // A team's database whose value doesn't say where it is fails the
        // start, naming it, rather than leaving the process an empty local
        // database in its place.
        let team_databases = crate::daemon::external_databases::bindings_of(databases.clone())
            .map_err(|err| ExecError::new(err.to_string()))?;
        // Gzipped: Linux refuses to start a process with any one environment
        // string over 128 KiB, and a large app's config, with its routes and
        // secret values, can pass that.
        spec.env.insert(
            RUNTIME_CONFIG_ENV.to_string(),
            encore_runtimecfg::encoding::encode_env_value(
                &self.runtime_config_with(secrets.clone(), team_databases),
            ),
        );
        *self.started_with.lock().expect("started_with poisoned") = Some(secrets);
        *self
            .started_databases
            .lock()
            .expect("started_databases poisoned") = Some(databases);

        spec.env.extend(self.ts_runtime_env());
        crate::python_runtime_env::configure_python_runtime(&mut spec.env);
        if self.python {
            // The process's environment is the one it is started in (the
            // daemon's, when no client gave one) under what is set here.
            let inherited = match &cx.unit.base_env {
                Some(base) => base.contains_key(PYTHON_UNBUFFERED_ENV),
                None => std::env::var_os(PYTHON_UNBUFFERED_ENV).is_some(),
            };
            unbuffered_python(
                &mut spec.env,
                inherited || cx.unit.env.contains_key(PYTHON_UNBUFFERED_ENV),
            );
        }
        spawn_supervised(&spec, &cx)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl ServiceExec {
    /// Lets go of the port kept for its process, if one still is: its
    /// process is about to bind it, or never will.
    pub(super) fn release_port(&self) {
        if let Some(port) = self.reserved.get() {
            port.release();
        }
    }

    /// What the run tells the process in its environment besides its runtime
    /// config: where to listen, and which service it is.
    fn run_env(&self) -> std::collections::BTreeMap<String, String> {
        let mut env = std::collections::BTreeMap::new();
        // In a test session, a process does what it does for a test on the
        // test's own data, which it asks the session for: it is told it is
        // in one (see `encore_sdk_core::test_data`).
        if self.env.env_type == super::runtime_config::EnvType::Test {
            env.insert(TEST_SESSION_ENV.to_string(), "1".to_string());
        }
        // A Worker listens on nothing: it is told which service it is of,
        // and which Worker.
        if let Some(worker) = &self.worker {
            env.insert(SERVICE_ENV.to_string(), self.service.clone());
            env.insert(WORKER_ENV.to_string(), worker.name.clone());
            return env;
        }
        env.insert(LISTEN_ADDR_ENV.to_string(), self.addr.to_string());
        // PORT too, for servers that read no Encore variables, as a deployed
        // service gets it from the supervisor.
        env.insert(PORT_ENV.to_string(), self.addr.port().to_string());
        env.insert(SERVICE_ENV.to_string(), self.service.clone());
        // A Gateway Program serves its gateway where the service would
        // listen: the run proxy sends it the gateway's requests there, and
        // the unit is ready once it accepts them.
        if self.gateway.is_some() {
            env.insert(GATEWAY_LISTEN_ENV.to_string(), format!("tcp:{}", self.addr));
        }
        env
    }

    /// Where the TypeScript SDK loads Encore's native Node.js addons, across
    /// all launch strategies; processes that do not use the SDK ignore it.
    /// A Gateway Program is also told where the runtime's gateway variant is,
    /// which its SDK loads instead: no other process loads it.
    fn ts_runtime_env(&self) -> std::collections::BTreeMap<String, String> {
        let mut libs = vec![
            ("ENCORE_RUNTIME_LIB", ts_runtime_path()),
            // Where `@encore.dev/framework` loads its own, the request decoder.
            ("ENCORE_API_RUNTIME_LIB", ts_api_runtime_path()),
        ];
        if self.gateway.is_some() {
            libs.push(("ENCORE_GATEWAY_RUNTIME_LIB", ts_gateway_runtime_path()));
        }
        libs.into_iter()
            .filter_map(|(key, path)| {
                Some((key.to_string(), path.ok()?.to_string_lossy().into_owned()))
            })
            .collect()
    }

    /// The gateway the service hosts, as its process was configured to serve
    /// it.
    pub(super) fn gateway(&self) -> Option<&Gateway> {
        self.gateway.as_ref()
    }

    /// The run's gateways its process was told of, by name, at their URLs.
    pub(super) fn gateway_urls(&self) -> &std::collections::BTreeMap<String, String> {
        &self.gateway_urls
    }

    /// The run's frontends its process was told of, by name, at their
    /// origins.
    pub(super) fn frontend_origins(&self) -> &std::collections::BTreeMap<String, Vec<String>> {
        &self.frontend_origins
    }

    /// Builds the `RuntimeConfig` for this service from the
    /// metadata, pointing its SQL connections and service-to-service calls at the
    /// run's database and reverse proxies.
    fn runtime_config(&self) -> encore_lib::runtimepb::RuntimeConfig {
        // One whose value doesn't parse fails the start (see `start`), and
        // is left out here.
        let team_databases =
            crate::daemon::external_databases::bindings_of(self.secrets.external_databases())
                .unwrap_or_default();
        self.runtime_config_with(self.secrets.current(), team_databases)
    }

    /// The secret values its process was last started with, if it has been.
    pub(super) fn started_secrets(&self) -> Option<encore_lib::secrets_user::UserSecrets> {
        self.started_with
            .lock()
            .expect("started_with poisoned")
            .clone()
    }

    /// The connection strings of the databases the app's team points
    /// elsewhere its process was last started with, if it has been.
    pub(super) fn started_databases(&self) -> Option<std::collections::BTreeMap<String, String>> {
        self.started_databases
            .lock()
            .expect("started_databases poisoned")
            .clone()
    }

    /// [`runtime_config`](Self::runtime_config), with `secrets` for the
    /// secret values, and the databases in `team_databases` reached where
    /// the app's team points them.
    fn runtime_config_with(
        &self,
        secrets: encore_lib::secrets_user::UserSecrets,
        team_databases: std::collections::BTreeMap<String, encore_lib::settings::SqlBinding>,
    ) -> encore_lib::runtimepb::RuntimeConfig {
        let bindings =
            crate::daemon::external_databases::with_cloud(&self.resource_bindings, team_databases);
        let mut generator =
            RuntimeConfigGenerator::new(self.meta.as_ref(), self.env.clone(), &self.deploy_id)
                .resource_bindings(Arc::new(bindings))
                .secrets(secrets)
                // The config values as they are now; later ones reach the
                // process through the live file, without a restart.
                .configs(self.configs.app_configs(&self.meta))
                .config_source(self.configs.live_path().to_string_lossy());

        // SQL: point every declared database at the run's database proxy. The
        // proxy brings each database up on demand on first connect and dials the
        // real backend itself, so this needs neither the cluster to be running
        // yet nor real credentials — the app addresses a database by its Encore
        // name (the proxy maps it to the physical database), as the service's
        // role, which the proxy dials it as; the password is a placeholder the
        // trusting proxy ignores.
        if let Some(resources) = self.meta.data.resources.as_ref() {
            let databases: Vec<SqlDatabaseConn> = resources
                .sql_databases
                .keys()
                .map(|name| SqlDatabaseConn {
                    encore_name: name.clone(),
                    cloud_name: name.clone(),
                    username: self.sql_user.clone(),
                    password: DEFAULT_SUPERUSER_PASSWORD.to_string(),
                })
                .collect();
            if !databases.is_empty() {
                generator = generator.sql_cluster(self.db_proxy_base.clone(), databases);
            }
        }

        // ClickHouse: the databases the service uses, through the run's
        // ClickHouse proxy, which starts each on its first request, as the
        // service's own user for the level it uses each at. Without a user
        // for a level, the SDK uses the next one up's: a service seen only
        // reading has no user that may write.
        if let Some(url) = &self.clickhouse_url {
            let access = crate::daemon::infra::clickhouse::roles::app_access(&self.meta);
            let databases: Vec<ClickHouseDatabaseConn> =
                crate::daemon::infra::clickhouse::database_names(&self.meta)
                    .iter()
                    .filter_map(|db| {
                        ClickHouseDatabaseConn::for_service(&access, &self.service, db)
                    })
                    .collect();
            if !databases.is_empty() {
                generator = generator.clickhouse(url.clone(), databases);
            }
        }

        // Object storage: point bucket access at the run's local emulator. The
        // generator only emits a bucket cluster when the metadata declares
        // buckets, so passing this whenever the emulator is up is harmless.
        if let Some(objects) = self.objects.as_ref() {
            generator =
                generator.objects(objects.endpoint.clone(), objects.public_base_url.clone());
        }

        // PubSub: point producer/consumer connections at the run's local NSQ
        // server. The generator only emits a pubsub cluster when the metadata
        // declares topics, so passing this whenever the server is up is harmless.
        if let Some(pubsub) = self.pubsub.as_ref() {
            generator = generator.pubsub(pubsub.clone());
        }

        // Cache: point cache clusters at the run's local Redis server. As with
        // the others, the generator only emits redis clusters when the metadata
        // declares caches, so passing this whenever the server is up is
        // harmless.
        if let Some(cache) = self.cache.as_ref() {
            generator = generator.cache(cache.host.clone(), cache.databases.clone());
        }

        // The routes the run hands out, redacting or not.
        generator = generator.routes(self.routes.clone());

        // Telemetry: the run's local telemetry receiver.
        if let Some(collector) = self.telemetry_collector.as_ref() {
            generator = generator
                .telemetry_collector(collector.clone())
                .head_sampling(self.head_sampling.clone());
        }

        // Service discovery: route service-to-service calls through the run's
        // reverse proxy, which resolves and starts services on demand. The proxy
        // picks the target off the first path segment and strips it, so each
        // service's base URL carries its own segment — the bare proxy base would
        // route every call by whatever its path happened to start with. Same
        // addressing the Gateway Clients use (`baseURL + "/<service>"`).
        if let Some(resources) = self.meta.data.resources.as_ref() {
            for service in resources.services.keys() {
                let base_url = format!("{}/{service}", self.proxy_base);
                generator = generator.service_url(service, base_url);
            }
        }

        // A Gateway Program serves the one gateway it hosts, as the slice
        // describes it. It forwards what it routes to the run proxy, where
        // service discovery points every service.
        if let Some(gateway) = &self.gateway {
            generator = generator
                .host_gateway(gateway.rid.clone())
                .gateway(gateway.clone());
        }
        // Every other gateway it is given, by its URL alone, which the
        // service's app metadata lists: how it learns the app's public URL.
        // It serves none of them.
        for (name, url) in &self.gateway_urls {
            if self
                .gateway
                .as_ref()
                .is_some_and(|gw| &gw.encore_name == name)
            {
                continue;
            }
            generator = generator.gateway(Gateway {
                rid: format!("gw:{name}"),
                encore_name: name.clone(),
                origins: vec![url.clone()],
                ..Default::default()
            });
        }
        // Every frontend it is given, at its origins, as the app metadata
        // lists them: its name on the app port, and its front. The run serves them by
        // name and port, so no service is named to serve one.
        for (name, origins) in &self.frontend_origins {
            generator = generator.frontend(encore_lib::runtimepb::Frontend {
                rid: format!("fe:{name}"),
                encore_name: name.clone(),
                origins: origins.clone(),
                service: String::new(),
            });
        }

        match &self.worker {
            Some(worker) => generator.for_worker(&self.service, &worker.name, self.shutdown),
            None => generator.for_service(&self.service),
        }
    }

    /// Whether this executor would inject the same environment as `other`: the
    /// same run command, address, and generated runtime config. The reload path
    /// uses this for frontend-hosting services, whose dev servers self-watch
    /// (HMR): instead of restarting on any source change (the fingerprint
    /// trigger), they restart only when what the daemon *injects* — read once
    /// at process start — would actually differ.
    pub(super) fn same_injection(&self, other: &ServiceExec) -> bool {
        self.launch == other.launch
            && self.addr == other.addr
            && self.telemetry_collector == other.telemetry_collector
            // Compared as messages, not encoded: the encoding of a map field
            // follows its iteration order, which differs from one build of the
            // same config to the next.
            && self.runtime_config() == other.runtime_config()
    }
}

/// Has the service unit `unit` keep `port`, the port of the address it was
/// built with, until its process is about to start.
pub(super) fn keep_port(unit: &Unit, port: ReservedPort) {
    if let Some(exec) = unit.exec.as_any().downcast_ref::<ServiceExec>() {
        let _ = exec.reserved.set(port);
    }
}

/// Lets go of the port the service unit `unit` keeps for its process, if it
/// still does.
pub(super) fn release_port(unit: &Unit) {
    if let Some(exec) = unit.exec.as_any().downcast_ref::<ServiceExec>() {
        exec.release_port();
    }
}

/// Python's switch for writing stdout and stderr as they are printed.
const PYTHON_UNBUFFERED_ENV: &str = "PYTHONUNBUFFERED";

/// Has a Python service write its output as it prints it. Writing to a pipe
/// rather than a terminal, Python holds stdout back in blocks of several KB,
/// so a service's lines reach the run, and the dashboard, late and in
/// bursts, and the last of them not at all if it crashes. Set unless the
/// environment the process is started in, or its launch, already says
/// (`already`): a developer's own value wins. Only the run sets it; a
/// deployed service keeps Python's buffering.
fn unbuffered_python(env: &mut std::collections::BTreeMap<String, String>, already: bool) {
    if !already && !env.contains_key(PYTHON_UNBUFFERED_ENV) {
        env.insert(PYTHON_UNBUFFERED_ENV.to_string(), "1".to_string());
    }
}

/// Resolves a service's launch into a program and arguments, falling back to the
/// `serve-stub` stand-in when it declares no command.
fn service_command(launch: &Launch) -> (String, Vec<String>) {
    match launch {
        Launch::Command { argv, .. } => match argv.split_first() {
            Some((program, args)) => (program.clone(), args.to_vec()),
            None => serve_stub_command(),
        },
        Launch::Stub => serve_stub_command(),
    }
}

/// Our own `serve-stub` subcommand, standing in for a service with no command.
fn serve_stub_command() -> (String, Vec<String>) {
    let exe = env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "encore".to_string());
    (exe, vec!["serve-stub".to_string()])
}

/// The default [`ServiceReadier`]: starts the instance through the manager,
/// whose `start_instance` resolves once it is built, spawned, and — by the
/// readiness probe [`build_service_unit`] gives it — accepting connections at
/// its address.
pub(super) struct ManagerReadier;

#[async_trait]
impl ServiceReadier for ManagerReadier {
    async fn ready(
        &self,
        service: String,
        instance: InstanceId,
        addr: SocketAddr,
        cause: String,
        manager: Manager,
        cancel: CancellationToken,
    ) -> Result<Upstream, ResolveError> {
        // Abandon the wait at once if the run is tearing down — with no ready
        // timeout the cancellation is what frees this task (and its manager
        // clone) for a service that never comes up. The teardown stops the unit.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ResolveError::Shutdown),
            started = manager.start_instance(service.clone(), instance, Some(cause)) => match started {
                Ok(()) => Ok(localhost_upstream(addr)),
                // The manager has already stopped a unit that never became ready.
                Err(ManagerError::NotReady { .. }) => Err(ResolveError::Timeout(service)),
                // Not started: something else serves where it was to.
                Err(err @ ManagerError::AddressTaken { .. }) => Err(ResolveError::AddressTaken {
                    service,
                    detail: err.to_string(),
                }),
                Err(err) => Err(ResolveError::StartFailed {
                    service,
                    detail: err.to_string(),
                }),
            },
        }
    }
}

/// Runs the stub server until the process is killed, answering every
/// request `200 OK`.
pub async fn serve_stub() -> anyhow::Result<()> {
    let addr =
        env::var(LISTEN_ADDR_ENV).map_err(|_| anyhow::anyhow!("{LISTEN_ADDR_ENV} is not set"))?;
    let service = env::var(SERVICE_ENV).unwrap_or_default();

    let listener = TcpListener::bind(&addr).await?;
    loop {
        let (mut stream, _) = listener.accept().await?;
        let service = service.clone();
        tokio::spawn(async move {
            // Read and discard the request head; we answer every request the
            // same way.
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;

            let body = format!("hello from {service}\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn python_is_unbuffered_unless_the_developer_says() {
        use std::collections::BTreeMap;
        let mut env = BTreeMap::new();
        super::unbuffered_python(&mut env, false);
        assert_eq!(env.get("PYTHONUNBUFFERED").map(String::as_str), Some("1"));

        // Set where the process is started: left to that.
        let mut env = BTreeMap::new();
        super::unbuffered_python(&mut env, true);
        assert!(!env.contains_key("PYTHONUNBUFFERED"));

        // Set by the launch: kept as it is.
        let mut env = BTreeMap::from([("PYTHONUNBUFFERED".to_string(), String::new())]);
        super::unbuffered_python(&mut env, false);
        assert_eq!(env.get("PYTHONUNBUFFERED").map(String::as_str), Some(""));
    }

    use super::*;
    use encore_lib::metapb::{Resources, Service};
    use encore_lib::runtimepb::RuntimeConfig;

    /// A [`ServiceExec`] for `service`, in an app whose only other service is
    /// `other`, pointed at a reverse proxy on `proxy_base`.
    fn exec(service: &str, other: &str, proxy_base: &str) -> ServiceExec {
        let services = [service, other]
            .iter()
            .map(|name| {
                (
                    name.to_string(),
                    Service {
                        name: name.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        ServiceExec {
            service: service.to_string(),
            addr: SocketAddr::from(([127, 0, 0, 1], 9000)),
            launch: Launch::Command {
                argv: vec!["true".to_string()],
                env: Default::default(),
                build: None,
            },
            meta: Arc::new(AppProto {
                data: encore_lib::metapb::Data {
                    resources: Some(Resources {
                        services,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            }),
            env: EnvDesc::local("app123", "my-app"),
            deploy_id: "local".to_string(),
            proxy_base: proxy_base.to_string(),
            db_proxy_base: "127.0.0.1:5432".to_string(),
            sql_user: "svc_users".to_string(),
            clickhouse_url: None,
            objects: None,
            pubsub: None,
            cache: None,
            telemetry_collector: None,
            head_sampling: encore_runtimecfg::sampling::Head::RECORD_ALL,
            routes: Default::default(),
            resource_bindings: Arc::new(ResourceBindings::default()),
            secrets: Default::default(),
            configs: Arc::new(crate::daemon::config::ConfigsForRun::with_live_path(
                PathBuf::from("/run/live-configs.json"),
            )),
            started_with: Default::default(),
            started_databases: Default::default(),
            reserved: Default::default(),
            frontend: false,
            python: false,
            gateway: None,
            gateway_urls: Default::default(),
            frontend_origins: Default::default(),
            worker: None,
            runtimes: Vec::new(),
            shutdown: None,
        }
    }

    fn decode(exec: &ServiceExec) -> RuntimeConfig {
        exec.runtime_config()
    }

    /// A service with nothing changed would be injected the same config,
    /// although the encoding of its map fields (service discovery here)
    /// follows their iteration order, which differs from one build of the
    /// config to the next.
    #[test]
    fn a_service_injects_the_same_config_twice() {
        let exec = exec("users", "orders", "http://127.0.0.1:4000");
        for _ in 0..20 {
            assert!(exec.same_injection(&exec));
        }
    }

    /// A service's app metadata lists every gateway it is given, with its
    /// URL, as a deployed service's does; it serves only the one it hosts.
    #[test]
    fn a_service_knows_the_gateways_it_is_given_by_their_urls() {
        let mut exec = exec("users", "orders", "http://127.0.0.1:4000");
        exec.gateway_urls = [
            ("api".to_string(), "http://api.localhost:4000".to_string()),
            (
                "admin".to_string(),
                "http://admin.localhost:4000".to_string(),
            ),
        ]
        .into();
        let config = decode(&exec);
        // Where the SDK core's app metadata reads them from.
        let gateways = config
            .infra
            .as_ref()
            .and_then(|infra| infra.resources.as_ref())
            .map(|resources| resources.gateways.clone())
            .unwrap_or_default();
        let mut urls: Vec<(String, String)> = gateways
            .into_iter()
            .map(|gw| (gw.encore_name, gw.origins.join(" ")))
            .collect();
        urls.sort();
        assert_eq!(
            urls,
            [
                (
                    "admin".to_string(),
                    "http://admin.localhost:4000".to_string()
                ),
                ("api".to_string(), "http://api.localhost:4000".to_string()),
            ]
        );
        let deployment = config.deployment.unwrap();
        assert!(deployment.hosted_gateways.is_empty(), "{deployment:?}");
    }

    /// A service's app metadata lists every frontend it is given, at its
    /// name on the app port and its front.
    #[test]
    fn a_service_knows_the_frontends_it_is_given_by_their_urls() {
        let mut exec = exec("users", "orders", "http://127.0.0.1:4000");
        let origins = vec![
            "http://web.localhost:4000".to_string(),
            "http://localhost:4100".to_string(),
        ];
        exec.frontend_origins = [("web".to_string(), origins.clone())].into();
        let frontends = decode(&exec).infra.unwrap().resources.unwrap().frontends;
        let named: Vec<_> = frontends
            .iter()
            .map(|f| {
                (
                    f.encore_name.as_str(),
                    f.origins.clone(),
                    f.service.as_str(),
                )
            })
            .collect();
        assert_eq!(named, [("web", origins, "")]);
    }

    /// A service is told where to watch for new config values.
    #[test]
    fn a_service_watches_the_runs_live_config_file() {
        let exec = exec("users", "orders", "http://127.0.0.1:4000");
        let resources = decode(&exec).infra.unwrap().resources.unwrap();
        assert_eq!(
            resources.config_source.and_then(|s| s.source),
            Some(encore_lib::runtimepb::config_source::Source::File(
                "/run/live-configs.json".into()
            ))
        );
    }

    /// A service hosting a gateway is its Gateway Program: told to serve the
    /// gateway where the service would listen, and given a slice hosting that
    /// gateway, with the run's propagation check on, which the program
    /// accepts as is.
    #[tokio::test]
    async fn a_gateway_program_is_told_to_serve_its_gateway_where_it_listens() {
        use encore_lib::runtimepb::gateway::Route;
        let mut exec = exec("edge", "users", "http://127.0.0.1:4000");
        // Any free port: the program binds it below.
        exec.addr = SocketAddr::from(([127, 0, 0, 1], 0));
        exec.telemetry_collector = Some("http://127.0.0.1:1".to_string());
        let gateway = Gateway {
            rid: "gw:edge".into(),
            encore_name: "edge".into(),
            origins: vec!["http://edge.localhost:4000".into()],
            cors: Some(Default::default()),
            routes: vec![Route {
                path: "/users/me".into(),
                methods: vec!["GET".into()],
                service: "users".into(),
                service_path: String::new(),
            }],

            ..Default::default()
        };
        exec.gateway = Some(gateway.clone());

        let env = exec.run_env();
        assert_eq!(env[GATEWAY_LISTEN_ENV], "tcp:127.0.0.1:0");
        assert_eq!(env[LISTEN_ADDR_ENV], "127.0.0.1:0");
        assert_eq!(env[SERVICE_ENV], "edge");
        // A TypeScript program loads the runtime's gateway variant from there.
        assert_eq!(
            exec.ts_runtime_env().get("ENCORE_GATEWAY_RUNTIME_LIB"),
            ts_gateway_runtime_path()
                .ok()
                .map(|path| path.to_string_lossy().into_owned())
                .as_ref()
        );

        let cfg = decode(&exec);
        let deployment = cfg.deployment.clone().unwrap();
        assert_eq!(deployment.hosted_gateways, ["gw:edge"]);
        assert_eq!(
            deployment.hosted_services[0].name, "edge",
            "the program is its service too"
        );
        let telemetry = deployment.observability.unwrap().telemetry.unwrap();
        assert!(telemetry.check_propagation);
        // Its edge spans keep credentials, as the daemon's gateways' do.
        assert_eq!(
            encore_gateway::edge::EdgeConfig::from_runtime_config(&cfg).credentials,
            encore_gateway::edge::Credentials::Recorded
        );
        let resources = cfg.infra.clone().unwrap().resources.unwrap();
        assert_eq!(resources.gateways, [gateway]);

        let program_env =
            encore_gateway::program::ProgramEnv::from_lookup(|key| env.get(key).cloned())
                .expect("the program reads its environment");
        let program = encore_gateway::program::Program::bind(&cfg, &program_env, Vec::new())
            .expect("the program takes its slice");
        assert_eq!(program.name(), "edge");
        match program.listen() {
            encore_gateway::program::Listen::Tcp(addr) => assert!(addr.ip().is_loopback()),
            other => panic!("the program listens on {other}, not loopback TCP"),
        }
    }

    /// An ordinary service is told nothing of gateways.
    #[test]
    fn a_service_hosting_no_gateway_serves_none() {
        let exec = exec("users", "orders", "http://127.0.0.1:4000");
        assert!(!exec.run_env().contains_key(GATEWAY_LISTEN_ENV));
        assert!(
            !exec
                .ts_runtime_env()
                .contains_key("ENCORE_GATEWAY_RUNTIME_LIB")
        );
        let cfg = decode(&exec);
        assert!(cfg.deployment.unwrap().hosted_gateways.is_empty());
        assert!(cfg.infra.unwrap().resources.unwrap().gateways.is_empty());
    }

    /// The proxy routes on the first path segment and strips it, so a service's
    /// advertised base URL has to carry its own segment: with the bare proxy
    /// base a caller's request would be routed by whatever its path started
    /// with (`/pkg.Service/Method` looking for a service named `pkg.Service`).
    #[test]
    fn service_discovery_urls_carry_the_proxy_route_segment() {
        let exec = exec("users", "orders", "http://127.0.0.1:4000");
        let deployment = decode(&exec).deployment.expect("deployment");
        let sd = deployment.service_discovery.expect("service discovery");

        assert_eq!(sd.services["users"].base_url, "http://127.0.0.1:4000/users");
        assert_eq!(
            sd.services["orders"].base_url,
            "http://127.0.0.1:4000/orders"
        );
    }

    /// A service reaches its databases through the run's database proxy as
    /// its own role, which the proxy dials them as.
    #[test]
    fn a_service_connects_to_its_databases_as_its_role() {
        let mut exec = exec("users", "orders", "http://127.0.0.1:4000");
        let mut meta = (*exec.meta).clone();
        meta.data.resources.as_mut().unwrap().sql_databases.insert(
            "users-db".to_string(),
            encore_lib::metapb::SqlDatabase {
                name: "users-db".to_string(),
                def: None,
            },
        );
        exec.meta = Arc::new(meta);
        let infra = decode(&exec).infra.expect("infra");
        let roles = infra.credentials.expect("credentials").sql_roles;
        assert_eq!(roles.len(), 1);
        assert_eq!(roles[0].username, "svc_users");
        let clusters = infra.resources.expect("resources").sql_clusters;
        assert_eq!(clusters[0].servers[0].host, "127.0.0.1:5432");
        assert_eq!(
            clusters[0].databases[0].conn_pools[0].role_rid,
            roles[0].rid
        );
    }

    /// A database the app's team points elsewhere for Local on Encore Cloud
    /// is reached there by a service. In a test session it is not: a test's
    /// databases are its own.
    #[test]
    fn a_service_reaches_a_database_its_team_points_elsewhere_where_it_points() {
        let app = tempfile::tempdir().unwrap();
        std::fs::write(app.path().join("encore.app.json"), r#"{"id": "shop"}"#).unwrap();
        let manager = Arc::new(crate::daemon::secrets::SecretManager::offline());
        let value = r#"{"connection_string": "postgresql://app:pw@team.example.com/users"}"#;
        manager.store_values("shop", [("sqldb::users-db", value.to_string())]);

        let mut exec = exec("users", "orders", "http://127.0.0.1:4000");
        let mut meta = (*exec.meta).clone();
        meta.data.resources.as_mut().unwrap().sql_databases.insert(
            "users-db".to_string(),
            encore_lib::metapb::SqlDatabase {
                name: "users-db".to_string(),
                def: None,
            },
        );
        exec.meta = Arc::new(meta);
        let hosts = |exec: &ServiceExec| -> Vec<String> {
            let infra = decode(exec).infra.expect("infra");
            let clusters = infra.resources.expect("resources").sql_clusters;
            clusters
                .iter()
                .flat_map(|c| c.servers.iter().map(|s| s.host.clone()))
                .collect()
        };

        exec.secrets = Arc::new(crate::daemon::secrets::SecretsForRun::new(
            app.path().to_path_buf(),
            manager.clone(),
        ));
        assert_eq!(hosts(&exec), ["team.example.com:5432"]);

        exec.secrets = Arc::new(crate::daemon::secrets::SecretsForRun::for_test_session(
            app.path().to_path_buf(),
            manager,
        ));
        assert_eq!(hosts(&exec), ["127.0.0.1:5432"]);
    }

    /// A Worker's process is told its service and its Worker, not where to
    /// listen, and its runtime config names the Worker, with no routes.
    #[test]
    fn a_worker_listens_on_nothing_and_its_config_names_it() {
        let mut worker = exec("users", "billing", "http://127.0.0.1:4000");
        worker.worker = Some(WorkerProcess {
            name: "indexer".to_string(),
        });
        worker.shutdown = Some(Duration::from_secs(600));
        let env = worker.run_env();
        assert_eq!(env.get(SERVICE_ENV).map(String::as_str), Some("users"));
        assert_eq!(env.get(WORKER_ENV).map(String::as_str), Some("indexer"));
        assert!(!env.contains_key(LISTEN_ADDR_ENV));
        assert!(!env.contains_key(PORT_ENV));

        let deployment = decode(&worker).deployment.expect("a deployment");
        let hosted = &deployment.hosted_services;
        assert_eq!(hosted.len(), 1);
        assert_eq!(hosted[0].name, "users");
        assert_eq!(hosted[0].worker.as_deref(), Some("indexer"));
        assert!(hosted[0].routes.is_empty());
        let total = deployment.graceful_shutdown.and_then(|g| g.total);
        assert_eq!(total.map(|t| t.seconds), Some(600));

        // The main process is told no Worker.
        let main = decode(&exec("users", "billing", "http://127.0.0.1:4000"));
        assert_eq!(main.deployment.unwrap().hosted_services[0].worker, None);
    }

    /// A Worker's unit is named after it, is exclusive, and is ready once it
    /// has stayed up.
    #[test]
    fn a_workers_unit_is_ready_once_it_has_stayed_up() {
        let exec = exec("users", "billing", "http://127.0.0.1:4000");
        let cfg = ServiceUnitConfig {
            name: "users".to_string(),
            addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            launch: exec.launch.clone(),
            working_dir: None,
            meta: exec.meta.clone(),
            env: exec.env.clone(),
            deploy_id: exec.deploy_id.clone(),
            proxy_base: exec.proxy_base.clone(),
            db_proxy_base: exec.db_proxy_base.clone(),
            sql_user: exec.sql_user.clone(),
            clickhouse_url: exec.clickhouse_url.clone(),
            objects: None,
            pubsub: None,
            cache: None,
            telemetry_collector: None,
            head_sampling: exec.head_sampling.clone(),
            routes: exec.routes.clone(),
            resource_bindings: exec.resource_bindings.clone(),
            secrets: exec.secrets.clone(),
            configs: exec.configs.clone(),
            frontend: false,
            python: false,
            gateway: None,
            gateway_urls: Default::default(),
            frontend_origins: Default::default(),
            worker: Some(WorkerProcess {
                name: "indexer".to_string(),
            }),
            runtimes: Vec::new(),
            shutdown: None,
            dev_hooks: Default::default(),
        };
        let unit = build_service_unit(cfg);
        assert_eq!(unit.name.as_str(), "worker:users.indexer");
        assert!(unit.exclusive);
        assert_eq!(unit.restart, RestartPolicy::Never);
        assert_eq!(
            unit.readiness.map(|r| r.probe),
            Some(Probe::Alive(WORKER_READY_AFTER))
        );
    }

    /// A service's port is kept from everything else until its process is
    /// about to start, and nothing else may serve there when it does.
    #[tokio::test]
    async fn a_services_port_is_its_own_until_it_starts() {
        let port = ReservedPort::any().unwrap();
        let addr = port.addr();
        let mut exec = exec("users", "billing", "http://127.0.0.1:4000");
        exec.addr = addr;
        let unit = build_service_unit(ServiceUnitConfig {
            name: "users".to_string(),
            addr,
            launch: exec.launch.clone(),
            working_dir: None,
            meta: exec.meta.clone(),
            env: exec.env.clone(),
            deploy_id: exec.deploy_id.clone(),
            proxy_base: exec.proxy_base.clone(),
            db_proxy_base: exec.db_proxy_base.clone(),
            sql_user: exec.sql_user.clone(),
            clickhouse_url: None,
            objects: None,
            pubsub: None,
            cache: None,
            telemetry_collector: None,
            head_sampling: exec.head_sampling.clone(),
            routes: exec.routes.clone(),
            resource_bindings: exec.resource_bindings.clone(),
            secrets: exec.secrets.clone(),
            configs: exec.configs.clone(),
            frontend: false,
            python: false,
            gateway: None,
            gateway_urls: Default::default(),
            frontend_origins: Default::default(),
            worker: None,
            runtimes: Vec::new(),
            shutdown: None,
            dev_hooks: Default::default(),
        });
        let readiness = unit.readiness.clone().expect("a probe");
        assert_eq!(readiness.probe, Probe::Tcp(addr));
        assert!(readiness.owned);

        keep_port(&unit, port);
        assert!(std::net::TcpListener::bind(addr).is_err());
        // The manager has it get ready just before it starts its process.
        unit.exec.prepare().await;
        crate::daemon::run::proc::bind_once_let_go(|| std::net::TcpListener::bind(addr))
            .expect("the port is the process's to bind");
    }
}
