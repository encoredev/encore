//! Runtime configuration for locally-running services.
//!
//! When the orchestrator starts a service it must hand the service runtime the
//! configuration describing its environment and the infrastructure it has
//! access to (databases, service discovery, graceful-shutdown timings, ...).
//! That configuration is the `encore.runtime.v1.RuntimeConfig` proto, which is
//! passed to the process via the `ENCORE_RUNTIME_CONFIG` environment variable.
//!
//! [`RuntimeConfigGenerator`] computes that config. It takes the parsed
//! application metadata (which declares the services and databases) together
//! with the connection details resolved by the [`InfraManager`], and produces a
//! [`RuntimeConfig`] tailored to host a single service.
//!
//! This mirrors the Go implementation under `cli/daemon/run/runtime_config2.go`,
//! scoped down to what the local daemon currently provisions: the environment,
//! the deployment (the hosted service, service discovery and shutdown timings),
//! and SQL, object-storage (buckets), pubsub (NSQ), cache (Redis) and secrets
//! infrastructure. Of the gateways, only the one a service hosts is
//! described, to the service's own process: the daemon serves the others.
//!
//! [`InfraManager`]: crate::daemon::infra::InfraManager

// The generator is used by the service executor to produce `ENCORE_RUNTIME_CONFIG`
// for each service it launches. A few builder options (deploy timestamp, custom
// shutdown timings) are part of the API but not yet wired by the orchestrator.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prost_types::{Duration as ProtoDuration, Timestamp};

use encore_lib::metapb;
use encore_lib::runtimepb::{
    AppConfig, AppSecret, Bucket as RuntimeBucket, BucketCluster, ClickHouseCluster,
    ClickHouseDatabase as RuntimeClickHouseDatabase, ClickHouseServer, ClickHouseUser,
    ConfigSource, Deployment, Environment, Gateway, GracefulShutdown, HostedService,
    Infrastructure, MetricsProvider, Observability, PubSubCluster, PubSubSubscription, PubSubTopic,
    RedisCluster, RedisConnectionPool, RedisDatabase, RedisRole, RedisServer, RuntimeConfig,
    SecretData, ServerKind, ServiceAuth, ServiceDiscovery, SqlCluster, SqlConnectionPool,
    SqlDatabase, SqlRole, SqlServer, Telemetry, TelemetryDestination, TlsConfig, bucket_cluster,
    config_source, environment, infrastructure, metrics_provider, pub_sub_cluster,
    pub_sub_subscription, pub_sub_topic, redis_role, secret_data, service_auth, service_discovery,
    telemetry_destination,
};
use encore_lib::secrets_user::UserSecrets;
use encore_lib::settings::{BucketBinding, ResourceBindings, SqlBinding, SqlPassword, SslMode};
use encore_parser::routes::MetaRoutes;
use encore_parser::{AppProto, source_index};

/// The daemon's local OTLP/gRPC endpoint as a runtime's telemetry destination.
pub fn local_collector(endpoint: &str) -> encore_runtimecfg::pb::TracingProvider {
    encore_runtimecfg::pb::TracingProvider::from(TelemetryDestination {
        rid: "trace-collector:local".into(),
        kind: Some(telemetry_destination::Kind::OtlpGrpc(
            encore_runtimecfg::pb::OtlpGrpc {
                auth: None,
                endpoint: endpoint.to_string(),
                ..Default::default()
            },
        )),
    })
}

/// How often runtimes export metrics to the daemon.
const LOCAL_METRICS_INTERVAL: Duration = Duration::from_secs(5);

/// The daemon's OTLP endpoint at `endpoint` as a runtime's one metrics
/// destination: cumulative.
pub fn local_metrics(endpoint: &str) -> Vec<MetricsProvider> {
    use encore_runtimecfg::observability::OtlpConfig;
    vec![MetricsProvider {
        temporality: metrics_provider::Temporality::Cumulative.into(),
        collection_interval: Some(proto_duration(LOCAL_METRICS_INTERVAL)),
        ..MetricsProvider::from(local_collector(endpoint).otlp_destination())
    }]
}

/// The kind of environment the application is running in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvType {
    Development,
    Production,
    Ephemeral,
    Test,
}

impl EnvType {
    fn to_proto(self) -> environment::Type {
        match self {
            EnvType::Development => environment::Type::Development,
            EnvType::Production => environment::Type::Production,
            EnvType::Ephemeral => environment::Type::Ephemeral,
            EnvType::Test => environment::Type::Test,
        }
    }
}

/// The cloud the application is running in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cloud {
    Local,
    Encore,
    Aws,
    Gcp,
    Azure,
}

impl Cloud {
    fn to_proto(self) -> environment::Cloud {
        match self {
            Cloud::Local => environment::Cloud::Local,
            Cloud::Encore => environment::Cloud::Encore,
            Cloud::Aws => environment::Cloud::Aws,
            Cloud::Gcp => environment::Cloud::Gcp,
            Cloud::Azure => environment::Cloud::Azure,
        }
    }
}

/// Identifies the environment a runtime config is being generated for.
#[derive(Debug, Clone)]
pub struct EnvDesc {
    pub app_id: String,
    pub app_slug: String,
    pub env_id: String,
    pub env_name: String,
    pub env_type: EnvType,
    pub cloud: Cloud,
}

impl EnvDesc {
    /// Returns the descriptor for a local run of the given application.
    pub fn local(app_id: impl Into<String>, app_slug: impl Into<String>) -> Self {
        Self {
            app_id: app_id.into(),
            app_slug: app_slug.into(),
            env_id: "local".to_string(),
            env_name: "local".to_string(),
            env_type: EnvType::Development,
            cloud: Cloud::Local,
        }
    }

    /// Returns the descriptor for a local `encore test` run of the application.
    pub fn test(app_id: impl Into<String>, app_slug: impl Into<String>) -> Self {
        Self {
            app_id: app_id.into(),
            app_slug: app_slug.into(),
            env_id: "test".to_string(),
            env_name: "test".to_string(),
            env_type: EnvType::Test,
            cloud: Cloud::Local,
        }
    }

    /// The runtime config's environment.
    pub fn environment(&self) -> Environment {
        Environment {
            app_id: self.app_id.clone(),
            app_slug: self.app_slug.clone(),
            env_id: self.env_id.clone(),
            env_name: self.env_name.clone(),
            env_type: self.env_type.to_proto() as i32,
            cloud: self.cloud.to_proto() as i32,
        }
    }
}

/// Resolved connection details for a single SQL database, as produced by the
/// infrastructure manager once its cluster is running.
#[derive(Debug, Clone)]
pub struct SqlDatabaseConn {
    /// The encore name of the database (matching the metadata).
    pub encore_name: String,
    /// The physical name of the database within the cluster.
    pub cloud_name: String,
    /// The role to authenticate as.
    pub username: String,
    /// The role's password.
    pub password: String,
}

/// A ClickHouse database a process is given: where it is on the server, and
/// the user of each access level it may use. A level without a user uses the
/// next one up's (see `ClickHouseDatabase` in the runtime config).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickHouseDatabaseConn {
    /// The Encore name of the database.
    pub encore_name: String,
    /// Its name on the server.
    pub cloud_name: String,
    pub read_user: Option<String>,
    pub write_user: Option<String>,
    pub admin_user: Option<String>,
    /// The password of each of the users.
    pub password: String,
}

impl ClickHouseDatabaseConn {
    /// The database as service `service` is given it: as its own user, for
    /// the level `access` says it uses the database at. `None` when it
    /// doesn't use it.
    pub fn for_service(
        access: &crate::daemon::infra::clickhouse::roles::AppAccess,
        service: &str,
        db: &str,
    ) -> Option<Self> {
        use crate::daemon::infra::clickhouse::roles::{Access, service_user};
        let (level, user) = service_user(access, service, db)?;
        let at = |l: Access| (l == level).then(|| user.clone());
        Some(ClickHouseDatabaseConn {
            encore_name: db.to_string(),
            cloud_name: db.to_string(),
            read_user: at(Access::Read),
            write_user: at(Access::Write),
            admin_user: at(Access::Admin),
            password: crate::daemon::infra::clickhouse::LOCAL_USER_PASSWORD.to_string(),
        })
    }

    /// The physical database `cloud_name` of database `encore_name` as a
    /// process hosting every service is given it: as `encore_app`, which
    /// holds every service's role, at every level.
    pub fn for_app(encore_name: &str, cloud_name: &str) -> Self {
        let app = crate::daemon::infra::clickhouse::roles::APP.to_string();
        ClickHouseDatabaseConn {
            encore_name: encore_name.to_string(),
            cloud_name: cloud_name.to_string(),
            read_user: Some(app.clone()),
            write_user: Some(app.clone()),
            admin_user: Some(app),
            password: crate::daemon::infra::clickhouse::LOCAL_USER_PASSWORD.to_string(),
        }
    }
}

/// Resolved object-storage emulator details for the runtime config.
#[derive(Debug, Clone)]
pub struct ObjectStorageConfig {
    /// The GCS-compatible emulator endpoint, e.g. `http://127.0.0.1:54321`.
    pub endpoint: String,
    /// The base URL public buckets are reachable at.
    pub public_base_url: String,
}

/// The graceful-shutdown timings to embed in the config.
///
/// The defaults mirror the Go daemon: a 10s total budget, cancelling shutdown
/// hooks 4s before the deadline and handlers 2s before it.
#[derive(Debug, Clone, Copy)]
pub struct ShutdownTimings {
    pub total: Duration,
    pub shutdown_hooks: Duration,
    pub handlers: Duration,
}

impl Default for ShutdownTimings {
    fn default() -> Self {
        Self {
            total: Duration::from_secs(10),
            shutdown_hooks: Duration::from_secs(4),
            handlers: Duration::from_secs(2),
        }
    }
}

/// Computes runtime configs for the services of an application.
///
/// Construct it with the parsed metadata and the environment descriptor, attach
/// the resolved infrastructure (SQL cluster host + databases) and service
/// addresses, then call [`for_service`] for each service to host.
///
/// [`for_service`]: RuntimeConfigGenerator::for_service
pub struct RuntimeConfigGenerator<'a> {
    meta: &'a AppProto,
    env: EnvDesc,
    deploy_id: String,
    deployed_at: Option<Timestamp>,
    /// The host of the shared local SQL cluster, if any databases are present.
    sql_host: Option<String>,
    /// Whether the process reaches `sql_host` over TLS.
    sql_tls: bool,
    /// Resolved database connections, keyed by encore database name.
    databases: BTreeMap<String, SqlDatabaseConn>,
    /// The URL of the ClickHouse server's HTTP interface the process
    /// reaches it at (a session's proxy, or the server), and the ClickHouse
    /// databases it is given.
    clickhouse: Option<(String, Vec<ClickHouseDatabaseConn>)>,
    /// Base URLs used for service discovery, keyed by service name.
    service_urls: BTreeMap<String, String>,
    /// The names of the gateways hosted by this deployment.
    hosted_gateways: Vec<String>,
    /// The gateways the infrastructure describes: their routes and CORS.
    gateways: Vec<Gateway>,
    /// The frontends the infrastructure describes: where each is reached.
    frontends: Vec<encore_lib::runtimepb::Frontend>,
    /// The object-storage emulator endpoint, if the app uses buckets.
    objects: Option<ObjectStorageConfig>,
    /// The local NSQ daemon address (`host:port`), if the app uses pubsub.
    pubsub: Option<String>,
    /// The local Redis server address (`host:port`), if the app uses caches,
    /// and the logical database each of the app's Redis databases is mounted
    /// as there.
    cache: Option<(String, BTreeMap<String, i32>)>,
    /// Resource overrides re-mapping individual resources to external providers.
    /// A resource present here is configured from its binding instead of the
    /// local emulator; resources absent here keep using the emulator.
    resource_bindings: Arc<ResourceBindings>,
    shutdown: ShutdownTimings,
    /// The local telemetry receiver's OTLP/gRPC endpoint, if it has started.
    telemetry_collector: Option<String>,
    /// Head sampling.
    head_sampling: encore_runtimecfg::sampling::Head,
    /// Whether the run redacts Sensitive Values: its services' routes then
    /// carry their rules as derived, rather than recording them as sent.
    redact: bool,
    /// The routes the run hands its services, as [`handed_routes`] makes
    /// them; derived from the metadata when not given.
    routes: Option<Arc<MetaRoutes>>,
    /// User secret values from `secrets.user.toml`. Nothing else supplies
    /// values in a local run — the platform does that in a deployed one.
    secrets: UserSecrets,
    /// The app configs' values, resolved from the app's config files (see
    /// [`crate::daemon::config`]).
    configs: Vec<AppConfig>,
    /// The live file a running service watches for new config values, if
    /// it gets them while it runs.
    config_source: Option<String>,
    /// The service listed first among the hosted services of a config that
    /// hosts them all: the one whose own secrets and configs win where two
    /// hosted services hold one name (see [`first_service`](Self::first_service)).
    first_service: Option<String>,
    /// The service a test process tests, which it hosts alone (see
    /// [`tested_service`](Self::tested_service)).
    tested_service: Option<String>,
    /// The secrets and the configs a system test suite's own code reads, by
    /// name (see [`read_by_suite`](Self::read_by_suite)).
    suite_secrets: BTreeSet<String>,
    suite_configs: BTreeSet<String>,
}

impl<'a> RuntimeConfigGenerator<'a> {
    /// Creates a new generator for the given metadata, environment and deploy id.
    pub fn new(meta: &'a AppProto, env: EnvDesc, deploy_id: impl Into<String>) -> Self {
        Self {
            meta,
            env,
            deploy_id: deploy_id.into(),
            deployed_at: None,
            sql_host: None,
            sql_tls: false,
            databases: BTreeMap::new(),
            clickhouse: None,
            service_urls: BTreeMap::new(),
            hosted_gateways: Vec::new(),
            gateways: Vec::new(),
            frontends: Vec::new(),
            objects: None,
            pubsub: None,
            cache: None,
            resource_bindings: Arc::new(ResourceBindings::default()),
            shutdown: ShutdownTimings::default(),
            telemetry_collector: None,
            head_sampling: encore_runtimecfg::sampling::Head::RECORD_ALL,
            // Local: recorded as sent, as the daemon's gateways do.
            redact: false,
            routes: None,
            secrets: UserSecrets::default(),
            configs: Vec::new(),
            config_source: None,
            first_service: None,
            tested_service: None,
            suite_secrets: BTreeSet::new(),
            suite_configs: BTreeSet::new(),
        }
    }

    /// Lists `service` first among the hosted services of a config that hosts
    /// them all ([`for_exec`](Self::for_exec), and [`for_tests`](Self::for_tests)
    /// of a process testing no one service).
    ///
    /// Such a process cannot tell which service reads a secret or config, so
    /// where two hosted services each hold their own value of one name, the
    /// first hosted service's is the one it gets. The service whose code the
    /// process runs is the one to put first: see [`service_at`].
    pub fn first_service(mut self, service: Option<String>) -> Self {
        self.first_service = service;
        self
    }

    /// Hosts only `service` in a test process ([`for_tests`](Self::for_tests)):
    /// the one it tests, the one its directory is in (see [`service_at`]).
    ///
    /// The SDK gives a process the secrets and configs of the services it
    /// hosts, and those given to every service. So it is given what a run's
    /// process of `service` is: its own, the shared ones its code reads and
    /// the global ones, and never another service's own value of a name, which
    /// a process hosting every service had to choose between, and could not
    /// where two other services each held one. `None` hosts every service,
    /// for a test process outside any service.
    pub fn tested_service(mut self, service: Option<String>) -> Self {
        self.tested_service = service;
        self
    }

    /// Names the secrets and the configs the code of a system test suite
    /// reads, for the config of the suite's own process.
    ///
    /// A shared secret or config is given to the services whose code reads
    /// it, and a suite's process, which hosts every service, has what each
    /// is given. One only the suite's code reads is given to no service, so
    /// the process would not have it: its config gives that one to every
    /// service it hosts, as a global one is.
    pub fn read_by_suite(
        mut self,
        secrets: impl IntoIterator<Item = String>,
        configs: impl IntoIterator<Item = String>,
    ) -> Self {
        self.suite_secrets = secrets.into_iter().collect();
        self.suite_configs = configs.into_iter().collect();
        self
    }

    /// Sets the secret values (with the app's `secrets.user.toml` over them).
    pub fn secrets(mut self, secrets: UserSecrets) -> Self {
        self.secrets = secrets;
        self
    }

    /// Sets the app configs' values.
    pub fn configs(mut self, configs: Vec<AppConfig>) -> Self {
        self.configs = configs;
        self
    }

    /// Names the live file the process watches for new config values.
    pub fn config_source(mut self, path: impl Into<String>) -> Self {
        self.config_source = Some(path.into());
        self
    }

    /// Sets the resource overrides re-mapping individual infrastructure
    /// resources to external providers (from the app's `[resources.*]` config).
    pub fn resource_bindings(mut self, bindings: Arc<ResourceBindings>) -> Self {
        self.resource_bindings = bindings;
        self
    }

    /// Records when the deployment was created.
    pub fn deployed_at(mut self, at: SystemTime) -> Self {
        self.deployed_at = Some(to_timestamp(at));
        self
    }

    /// Sets the shared SQL cluster host and the databases reachable through it.
    ///
    /// Only databases that are also declared in the metadata are emitted, so
    /// passing connections for unknown databases is harmless.
    pub fn sql_cluster(
        mut self,
        host: impl Into<String>,
        databases: impl IntoIterator<Item = SqlDatabaseConn>,
    ) -> Self {
        self.sql_host = Some(host.into());
        self.databases = databases
            .into_iter()
            .map(|db| (db.encore_name.clone(), db))
            .collect();
        self
    }

    /// Has the process reach the SQL cluster over TLS, without checking its
    /// certificate: an external cluster's `sslmode = "require"`, which `encore
    /// exec` dials directly rather than through a run's proxy. A unix socket
    /// goes without, as the daemon reaches it.
    pub fn sql_tls(mut self, tls: bool) -> Self {
        self.sql_tls = tls;
        self
    }

    /// Sets the URL the ClickHouse server is reached at and the ClickHouse
    /// databases the process is given, each with its users.
    pub fn clickhouse(
        mut self,
        url: impl Into<String>,
        databases: impl IntoIterator<Item = ClickHouseDatabaseConn>,
    ) -> Self {
        self.clickhouse = Some((url.into(), databases.into_iter().collect()));
        self
    }

    /// Registers the base URL another service can be reached at, for inclusion
    /// in service discovery.
    pub fn service_url(mut self, service: impl Into<String>, base_url: impl Into<String>) -> Self {
        self.service_urls.insert(service.into(), base_url.into());
        self
    }

    /// Registers a base URL for every service declared in the metadata, as
    /// `url` makes it from the service's name, for inclusion in service
    /// discovery.
    pub fn every_service_url(mut self, url: impl Fn(&str) -> String) -> Self {
        if let Some(resources) = self.meta.data.resources.as_ref() {
            for service in resources.services.keys() {
                self.service_urls.insert(service.clone(), url(service));
            }
        }
        self
    }

    /// Marks a gateway as hosted by this deployment.
    pub fn host_gateway(mut self, gateway: impl Into<String>) -> Self {
        self.hosted_gateways.push(gateway.into());
        self
    }

    /// Describes `gateway` in the infrastructure: the routes it serves and
    /// its CORS policy, what a process serving it is configured from.
    pub fn gateway(mut self, gateway: Gateway) -> Self {
        self.gateways.push(gateway);
        self
    }

    /// Describes every gateway declared in the metadata by its URL alone, as
    /// `url` makes it from the gateway's name: what the app metadata lists.
    pub fn every_gateway_url(mut self, url: impl Fn(&str) -> String) -> Self {
        if let Some(resources) = self.meta.data.resources.as_ref() {
            for name in resources.gateways.keys() {
                self.gateways.push(Gateway {
                    rid: format!("gw:{name}"),
                    encore_name: name.clone(),
                    origins: vec![url(name)],
                    ..Default::default()
                });
            }
        }
        self
    }

    /// Describes `frontend` in the infrastructure: where it is reached, as
    /// the app metadata gives it.
    pub fn frontend(mut self, frontend: encore_lib::runtimepb::Frontend) -> Self {
        self.frontends.push(frontend);
        self
    }

    /// Describes every frontend declared in the metadata at the one origin
    /// `url` makes from its name: what the app metadata lists.
    pub fn every_frontend_url(mut self, url: impl Fn(&str) -> String) -> Self {
        if let Some(resources) = self.meta.data.resources.as_ref() {
            for name in resources.frontends.keys() {
                self.frontends.push(encore_lib::runtimepb::Frontend {
                    rid: format!("fe:{name}"),
                    encore_name: name.clone(),
                    origins: vec![url(name)],
                    service: String::new(),
                });
            }
        }
        self
    }

    /// Points object-storage buckets at the local emulator serving on
    /// `endpoint`, with public buckets reachable under `public_base_url`.
    pub fn objects(
        mut self,
        endpoint: impl Into<String>,
        public_base_url: impl Into<String>,
    ) -> Self {
        self.objects = Some(ObjectStorageConfig {
            endpoint: endpoint.into(),
            public_base_url: public_base_url.into(),
        });
        self
    }

    /// Points pubsub at the local NSQ daemon serving on `host` (`host:port`).
    pub fn pubsub(mut self, host: impl Into<String>) -> Self {
        self.pubsub = Some(host.into());
        self
    }

    /// Points Redis databases at the local Redis server on `host` (`host:port`),
    /// each as the logical database `databases` says it is mounted as there.
    pub fn cache(mut self, host: impl Into<String>, databases: BTreeMap<String, i32>) -> Self {
        self.cache = Some((host.into(), databases));
        self
    }

    /// Names the local telemetry receiver (an OTLP/gRPC endpoint) as the
    /// runtime's telemetry destination.
    pub fn telemetry_collector(mut self, endpoint: impl Into<String>) -> Self {
        self.telemetry_collector = Some(endpoint.into());
        self
    }

    /// Has the services' routes redact Sensitive Values when `redact`, as
    /// deployed environments do, and record them as sent otherwise, as a
    /// local run does unless asked to redact them.
    pub fn redact(mut self, redact: bool) -> Self {
        self.redact = redact;
        self
    }

    /// Gives the services `routes`, as the run hands them out
    /// ([`handed_routes`]), rather than deriving them from the metadata.
    pub fn routes(mut self, routes: Arc<MetaRoutes>) -> Self {
        self.routes = Some(routes);
        self
    }

    /// Sets head sampling, applied with the telemetry collector.
    pub fn head_sampling(mut self, head: encore_runtimecfg::sampling::Head) -> Self {
        self.head_sampling = head;
        self
    }

    /// Overrides the graceful-shutdown timings (defaults: [`ShutdownTimings::default`]).
    pub fn shutdown_timings(mut self, timings: ShutdownTimings) -> Self {
        self.shutdown = timings;
        self
    }

    /// Computes the runtime config for hosting the named service.
    ///
    /// The resulting config hosts a single service but still describes all of
    /// the application's infrastructure and the locations of the other services
    /// so the hosted service can reach them.
    pub fn for_service(&self, service: &str) -> RuntimeConfig {
        RuntimeConfig {
            environment: Some(self.environment()),
            infra: Some(self.infrastructure()),
            deployment: Some(self.deployment(service)),
            encore_platform: None,
        }
    }

    /// Computes the runtime config for the process of `service`'s Worker
    /// `worker` (parser ADR 0014): its service's, naming the Worker, with no
    /// routes, as it serves none, and `shutdown` as its graceful shutdown's
    /// total when it has one of its own.
    pub fn for_worker(
        &self,
        service: &str,
        worker: &str,
        shutdown: Option<Duration>,
    ) -> RuntimeConfig {
        let mut cfg = self.for_service(service);
        let deployment = cfg.deployment.as_mut().expect("a service's config has one");
        for hosted in &mut deployment.hosted_services {
            hosted.worker = Some(worker.to_string());
            hosted.routes.clear();
        }
        stop_within(&mut cfg, shutdown);
        cfg
    }

    /// Computes a runtime config for a test process (used by `encore test` test
    /// mode): hosting the service it tests alone, when it tests one
    /// ([`tested_service`](Self::tested_service)), or else every service, and
    /// every gateway declared in the metadata either way. Service discovery has
    /// the locations given with [`service_url`](Self::service_url) or
    /// [`every_service_url`](Self::every_service_url): no service runs under
    /// `encore test`, so the daemon gives each the endpoint that answers
    /// every call with an error (see [`calls`](crate::daemon::test::calls)),
    /// for a lookup to succeed and a call to say it should be mocked. No
    /// gateway or frontend runs either, and the daemon gives each the same
    /// endpoint's URL, with [`every_gateway_url`](Self::every_gateway_url)
    /// and [`every_frontend_url`](Self::every_frontend_url). Tests export no
    /// metrics.
    pub fn for_tests(&self) -> RuntimeConfig {
        let mut deployment = self.deployment_hosting(self.tested_service.as_deref());
        if let Some(observability) = deployment.observability.as_mut() {
            observability.metrics.clear();
        }
        RuntimeConfig {
            environment: Some(self.environment()),
            infra: Some(self.infrastructure()),
            deployment: Some(deployment),
            encore_platform: None,
        }
    }

    /// Computes a runtime config that hosts EVERY service and gateway declared
    /// in the metadata, for a single `encore exec`'d process that may touch any
    /// service's resources. Produces the same shape as [`for_tests`](Self::for_tests)
    /// today, but is a separate entry point so the two modes can diverge.
    pub fn for_exec(&self) -> RuntimeConfig {
        RuntimeConfig {
            environment: Some(self.environment()),
            infra: Some(self.infrastructure()),
            deployment: Some(self.deployment_hosting(None)),
            encore_platform: None,
        }
    }

    fn environment(&self) -> Environment {
        self.env.environment()
    }

    fn infrastructure(&self) -> Infrastructure {
        let (sql_clusters, sql_roles) = self.sql_config();
        let (redis_clusters, redis_roles) = self.redis_config();
        let (clickhouse_clusters, clickhouse_users) = self.clickhouse_config();
        Infrastructure {
            resources: Some(infrastructure::Resources {
                gateways: self.gateways.clone(),
                // Where each is reached, for the app metadata: a local run
                // serves each frontend at its front (see `run::front`), by
                // port.
                frontends: self.frontends.clone(),
                sql_clusters,
                pubsub_clusters: self.pubsub_config(),
                redis_clusters,
                app_secrets: self.app_secrets(),
                // Local values are embedded directly; no external vault.
                secret_providers: Vec::new(),
                bucket_clusters: self.bucket_config(),
                app_configs: self.app_configs(),
                config_source: self.config_source.as_ref().map(|file| ConfigSource {
                    source: Some(config_source::Source::File(file.clone())),
                }),
                // A local run's processes get what the app's `.env` files set
                // in the environment it starts them with.
                env_vars: Vec::new(),
                clickhouse_clusters,
            }),
            credentials: Some(infrastructure::Credentials {
                client_certs: Vec::new(),
                sql_roles,
                redis_roles,
                clickhouse_users,
            }),
        }
    }

    /// Builds the object-storage bucket clusters.
    ///
    /// Buckets are partitioned by whether they are remapped (have a
    /// `[resources.objects]` binding) or local. Each remapped bucket becomes its
    /// own cluster with the real provider (S3/GCS) and cloud name from its URI.
    /// The remaining buckets share a single GCS-provider cluster pointed at the
    /// local emulator (anonymous, with an endpoint override and local signing),
    /// emitted only when the emulator endpoint is set. Mirrors the Go daemon's
    /// bucket block in `runtime_config2.go` for the local case.
    /// The app's secret values, from `secrets.user.toml`, each with the
    /// services it is given to.
    ///
    /// Each value is taken from the table the app's declaration says: a
    /// service's own secret from its `[<name>]` table, given to that
    /// service, so several services may each have their own value of one name;
    /// a shared or global one from `[shared]`, given to the services whose code
    /// reads it, or to every service. An entry in the other table — left over
    /// from before the secret changed scope, say — is ignored, so a service is
    /// never given two values of one name. So is a value the app does not
    /// declare, and a shared one no service reads, unless the code of the
    /// system test suite the config is for does
    /// ([`read_by_suite`](Self::read_by_suite)). Values are embedded
    /// directly — this is a local run, and the file is already plaintext on
    /// the developer's disk.
    ///
    /// Secrets the app declares but the file does not set are simply absent:
    /// the SDKs read one as the zero value, `""`, like one set empty, and the
    /// daemon says which have no value.
    fn app_secrets(&self) -> Vec<AppSecret> {
        let Some(resources) = self.meta.data.resources.as_ref() else {
            return Vec::new();
        };
        if resources.secrets.is_empty() {
            return Vec::new();
        }

        let embed = |name: &str, value: &str, rid: String, services: Vec<String>| AppSecret {
            rid,
            encore_name: name.to_string(),
            data: Some(SecretData {
                encoding: secret_data::Encoding::None as i32,
                source: Some(secret_data::Source::Embedded(value.as_bytes().to_vec())),
                sub_path: None,
            }),
            services,
        };

        let shared = self.secrets.shared.iter().filter_map(|(name, value)| {
            let mut services = shared_secret_readers(&self.meta.data, name);
            if services.is_empty()
                && self.suite_secrets.contains(name)
                && declares_shared_secret(&self.meta.data, name)
            {
                services = vec![encore_lib::runtimepb::EVERY_SERVICE.to_string()];
            }
            (!services.is_empty()).then(|| embed(name, value, format!("secret:{name}"), services))
        });
        let per_service = self.secrets.services.iter().flat_map(|(svc, secrets)| {
            secrets.iter().filter_map(move |(name, value)| {
                // The parser keys local secrets by "<service>.<name>". Reuse
                // that part of the resource ID instead of scanning all declarations.
                const PREFIX: &str = "secret:";
                let rid = format!("{PREFIX}{svc}.{name}");
                let secret = resources.secrets.get(&rid[PREFIX.len()..])?;
                is_own_secret(secret, svc, name).then(|| embed(name, value, rid, vec![svc.clone()]))
            })
        });
        shared.chain(per_service).collect()
    }

    /// The app configs' values, each with the services it is given to. A
    /// shared one no service's code reads is given to none, unless the code
    /// of the system test suite the config is for reads it
    /// ([`read_by_suite`](Self::read_by_suite)).
    fn app_configs(&self) -> Vec<AppConfig> {
        let mut configs = self.configs.clone();
        // Only a shared config no service reads is given to no service.
        for config in configs.iter_mut().filter(|c| c.services.is_empty()) {
            if self.suite_configs.contains(&config.encore_name) {
                config.services = vec![encore_lib::runtimepb::EVERY_SERVICE.to_string()];
            }
        }
        configs
    }

    fn bucket_config(&self) -> Vec<BucketCluster> {
        let buckets = match self.meta.data.resources.as_ref() {
            Some(r) if !r.buckets.is_empty() => &r.buckets,
            _ => return Vec::new(),
        };

        let mut names: Vec<&String> = buckets.keys().collect();
        names.sort();

        let mut clusters = Vec::new();
        let mut local_entries = Vec::new();
        let public_base = self
            .objects
            .as_ref()
            .map(|o| o.public_base_url.trim_end_matches('/').to_string());

        for name in names {
            let b = &buckets[name];
            if let Some(binding) = self.resource_bindings.objects.get(&b.name) {
                clusters.push(remapped_bucket_cluster(b, binding));
                continue;
            }
            // Local bucket: only emit an entry if the emulator is running.
            let Some(public_base) = public_base.as_ref() else {
                continue;
            };
            local_entries.push(local_bucket(b, public_base, None));
        }

        if !local_entries.is_empty()
            && let Some(objects) = self.objects.as_ref()
        {
            clusters.push(BucketCluster {
                rid: "bucket-cluster:local".to_string(),
                buckets: local_entries,
                // Anonymous GCS provider pointed at the local emulator, with
                // local signing enabled so the SDK can mint presigned URLs
                // against the emulator (using a throwaway key).
                provider: Some(bucket_cluster::Provider::Gcs(bucket_cluster::Gcs {
                    endpoint: Some(objects.endpoint.clone()),
                    anonymous: true,
                    local_sign: Some(local_sign_options(objects.public_base_url.clone())),
                })),
            });
        }

        clusters
    }

    /// Builds the pubsub clusters.
    ///
    /// A topic the resource bindings put on an NSQ Encore doesn't run
    /// (`[resources.pubsub]`, or `[pubsub] default-broker`) is on a cluster
    /// of that NSQ's hosts, under its name there, with each of its
    /// subscriptions the channel of the subscription's name; one whose name
    /// there NSQ doesn't take is left out, as the run says (see
    /// `invalid_remapped_topics`), so that the SDK never sees it. Every other
    /// topic is on one cluster pointed at the local server, when an NSQ host
    /// is set: the local server isn't started when every topic is remapped.
    /// Topic and channel names on the local server are mapped through
    /// [`ensure_valid_nsq_name`] so the runtime's NSQ client never sees a name
    /// it would reject. Mirrors the Go daemon's pubsub block in
    /// `runtime_config2.go`.
    fn pubsub_config(&self) -> Vec<PubSubCluster> {
        let resources = match self.meta.data.resources.as_ref() {
            Some(r) if !r.pubsub_topics.is_empty() => r,
            _ => return Vec::new(),
        };

        // The topics and subscriptions on each cluster, by its hosts: `None`
        // is the local server's.
        type Cluster = (Vec<PubSubTopic>, Vec<PubSubSubscription>);
        let mut clusters: BTreeMap<Option<Vec<String>>, Cluster> = BTreeMap::new();
        let place = |name: &str| match self.resource_bindings.pubsub_topic(name) {
            Some(remapped) if remapped.name_error().is_some() => None,
            Some(remapped) => Some((Some(remapped.hosts), remapped.topic)),
            None => Some((None, ensure_valid_nsq_name(name))),
        };

        let mut topic_names: Vec<&String> = resources.pubsub_topics.keys().collect();
        topic_names.sort();
        for name in topic_names {
            let t = &resources.pubsub_topics[name];
            let delivery_guarantee = match t.delivery_guarantee {
                // meta v2: 0 = AT_LEAST_ONCE, 1 = EXACTLY_ONCE.
                1 => pub_sub_topic::DeliveryGuarantee::ExactlyOnce,
                _ => pub_sub_topic::DeliveryGuarantee::AtLeastOnce,
            };
            let Some((hosts, cloud_name)) = place(&t.name) else {
                continue;
            };
            clusters.entry(hosts).or_default().0.push(PubSubTopic {
                rid: format!("topic:{}", t.name),
                encore_name: t.name.clone(),
                cloud_name,
                delivery_guarantee: delivery_guarantee as i32,
                ordered: t.ordered,
                payload_redaction: encore_parser::pubsub_schema::redaction(t),
                provider_config: None,
            });
        }

        let mut sub_keys: Vec<&String> = resources.pubsub_subscriptions.keys().collect();
        sub_keys.sort();
        for key in sub_keys {
            let s = &resources.pubsub_subscriptions[key];
            let Some((hosts, topic_cloud_name)) = place(&s.topic) else {
                continue;
            };
            clusters
                .entry(hosts)
                .or_default()
                .1
                .push(pubsub_subscription_config(
                    s,
                    topic_cloud_name,
                    ensure_valid_nsq_name(&s.name),
                    resources.pubsub_topics.get(&s.topic),
                ));
        }

        clusters
            .into_iter()
            .filter_map(|(hosts, (topics, subscriptions))| {
                let (rid, hosts) = match hosts {
                    Some(hosts) => (format!("pubsub-cluster:nsq:{}", hosts.join(",")), hosts),
                    None => (
                        "pubsub-cluster:local".to_string(),
                        vec![self.pubsub.clone()?],
                    ),
                };
                Some(PubSubCluster {
                    rid,
                    topics,
                    subscriptions,
                    provider: Some(pub_sub_cluster::Provider::Nsq(pub_sub_cluster::Nsq {
                        hosts,
                    })),
                })
            })
            .collect()
    }

    /// Builds the Redis clusters backing the app's Redis databases, and the one
    /// role their connection pools authenticate with.
    ///
    /// Every declared Redis database is served by the one local Redis server, as
    /// the logical database it is mounted as there, however many there are: the
    /// local server has no limit on them. The server hands out the numbers, and
    /// knows a database by its name on disk (see `encore_infra_emu::redis`), so
    /// a database finds what it stored whatever others are added or removed.
    /// One not mounted is left out. Each has a key prefix too (see
    /// `RedisDatabase.key_prefix`), which is what the Go daemon relied on.
    ///
    /// The role carries no `auth` (the local server takes none), but it must
    /// exist and each database must carry a read-write pool referencing it: the
    /// runtime connects through pools only, and a database without one is
    /// *skipped* — every operation on it then fails, as on a database that
    /// was never set up.
    fn redis_config(&self) -> (Vec<RedisCluster>, Vec<RedisRole>) {
        const ROLE_RID: &str = "redis-role:local";

        let Some((host, mounted)) = self.cache.as_ref() else {
            return (Vec::new(), Vec::new());
        };
        let names: Vec<(&str, i32)> = match self.meta.data.resources.as_ref() {
            Some(r) => redis_names(r)
                .into_iter()
                .filter_map(|name| Some((name, *mounted.get(name)?)))
                .collect(),
            None => Vec::new(),
        };
        if names.is_empty() {
            return (Vec::new(), Vec::new());
        }

        let databases = names
            .into_iter()
            .map(|(name, database_idx)| {
                RedisDatabase {
                    rid: format!("redis-db:{name}"),
                    encore_name: name.to_string(),
                    database_idx,
                    key_prefix: Some(redis_key_prefix(name)),
                    conn_pools: vec![RedisConnectionPool {
                        is_readonly: false,
                        role_rid: ROLE_RID.to_string(),
                        // Zero means the runtime's own defaults.
                        min_connections: 0,
                        max_connections: 0,
                    }],
                }
            })
            .collect();

        let clusters = vec![RedisCluster {
            rid: "redis-cluster:local".to_string(),
            servers: vec![RedisServer {
                rid: "redis-server:local".to_string(),
                host: host.clone(),
                kind: ServerKind::Primary as i32,
                tls_config: None,
            }],
            databases,
            // The server is a real one the daemon runs, not an in-process
            // fallback for the runtime to start on its own.
            in_memory: false,
        }];
        let roles = vec![RedisRole {
            rid: ROLE_RID.to_string(),
            client_cert_rid: None,
            // No `auth`: the local server takes none.
            auth: None,
        }];
        (clusters, roles)
    }

    /// Builds the SQL clusters and the roles they reference.
    ///
    /// Databases are partitioned by whether they are remapped (have a
    /// `[resources.postgres]` binding) or local. Each remapped database becomes its
    /// own external cluster (its host, cloud name, role and TLS taken from the
    /// URI). The remaining databases share a single local cluster with one
    /// primary server pointed at the run's database proxy; their roles are
    /// deduplicated by username so a shared local superuser yields one role.
    fn sql_config(&self) -> (Vec<SqlCluster>, Vec<SqlRole>) {
        const CLUSTER_RID: &str = "cluster:local";

        let declared = self
            .meta
            .data
            .resources
            .as_ref()
            .map(|r| {
                let mut names: Vec<&String> = r.sql_databases.keys().collect();
                names.sort();
                names
            })
            .unwrap_or_default();

        let mut clusters = Vec::new();
        let mut roles: BTreeMap<String, SqlRole> = BTreeMap::new();
        let mut local_roles: BTreeMap<String, SqlRole> = BTreeMap::new();
        let mut local_databases = Vec::new();

        for name in declared {
            if let Some(binding) = self.resource_bindings.postgres.get(name) {
                let (cluster, role) = external_sql_cluster(name, binding);
                roles.entry(role.rid.clone()).or_insert(role);
                clusters.push(cluster);
                continue;
            }

            // Local database, reached through the run's database proxy.
            let Some(db) = self.databases.get(name) else {
                continue;
            };
            let role_rid = format!("role:{CLUSTER_RID}:{}", db.username);
            local_roles
                .entry(role_rid.clone())
                .or_insert_with(|| SqlRole {
                    rid: role_rid.clone(),
                    username: db.username.clone(),
                    password: Some(embedded_secret(&db.password)),
                    client_cert_rid: None,
                    ..Default::default()
                });
            local_databases.push(SqlDatabase {
                rid: format!("db:{}", db.encore_name),
                encore_name: db.encore_name.clone(),
                cloud_name: db.cloud_name.clone(),
                conn_pools: vec![SqlConnectionPool {
                    is_readonly: false,
                    role_rid,
                    // Leave the bounds at zero so the runtime picks its defaults.
                    min_connections: 0,
                    max_connections: 0,
                    service_roles: Default::default(),
                }],
            });
        }

        // The local cluster only materializes when its proxy host is known.
        if !local_databases.is_empty()
            && let Some(host) = &self.sql_host
        {
            clusters.push(SqlCluster {
                rid: CLUSTER_RID.to_string(),
                servers: vec![SqlServer {
                    rid: "server:local".to_string(),
                    host: host.clone(),
                    kind: ServerKind::Primary as i32,
                    tls_config: (self.sql_tls && !host.starts_with('/')).then(unverified_tls),
                }],
                databases: local_databases,
            });
            roles.extend(local_roles);
        }

        (clusters, roles.into_values().collect())
    }

    /// The ClickHouse cluster of the databases the process is given, on the
    /// one server, and their users. Only databases the metadata declares.
    fn clickhouse_config(&self) -> (Vec<ClickHouseCluster>, Vec<ClickHouseUser>) {
        let Some((url, databases)) = &self.clickhouse else {
            return (Vec::new(), Vec::new());
        };
        let declared = |name: &str| {
            self.meta
                .data
                .resources
                .as_ref()
                .is_some_and(|r| r.clickhouse_databases.contains_key(name))
        };
        let mut users: BTreeMap<String, ClickHouseUser> = BTreeMap::new();
        let mut rid_of = |user: &Option<String>, password: &str| -> String {
            let Some(user) = user else {
                return String::new();
            };
            let rid = format!("clickhouse-user:{user}");
            users.entry(rid.clone()).or_insert_with(|| ClickHouseUser {
                rid: rid.clone(),
                username: user.clone(),
                password: Some(embedded_secret(password)),
                client_cert_rid: None,
            });
            rid
        };
        let databases: Vec<RuntimeClickHouseDatabase> = databases
            .iter()
            .filter(|db| declared(&db.encore_name))
            .map(|db| RuntimeClickHouseDatabase {
                rid: format!("clickhouse-db:{}", db.encore_name),
                encore_name: db.encore_name.clone(),
                cloud_name: db.cloud_name.clone(),
                read_user_rid: rid_of(&db.read_user, &db.password),
                write_user_rid: rid_of(&db.write_user, &db.password),
                admin_user_rid: rid_of(&db.admin_user, &db.password),
                max_connections: 0,
                service_roles: Default::default(),
            })
            .collect();
        if databases.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let cluster = ClickHouseCluster {
            rid: "clickhouse:local".to_string(),
            servers: vec![ClickHouseServer {
                rid: "clickhouse-server:local".to_string(),
                url: url.clone(),
                kind: ServerKind::Primary as i32,
                tls_config: None,
            }],
            databases,
        };
        (vec![cluster], users.into_values().collect())
    }

    /// The deployment's observability config: the local OTLP receiver,
    /// when running, stores traces, payload events, and metrics directly.
    fn observability(&self) -> Observability {
        let Some(url) = &self.telemetry_collector else {
            return Observability::default();
        };
        let mut provider = local_collector(url);
        provider.sampling_config = self.head_sampling.to_rules();
        Observability {
            tracing: vec![provider],
            metrics: local_metrics(url),
            telemetry: Some(Telemetry {
                capture_cache_keys: true,
                check_propagation: true,
                record_credentials: true,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// The routes of every endpoint each service declares, by service name,
    /// from the metadata's API specs, recording Sensitive Values as sent
    /// unless the run redacts.
    fn declared_routes(&self) -> Arc<MetaRoutes> {
        match &self.routes {
            Some(routes) => routes.clone(),
            None => handed_routes(
                Arc::new(encore_parser::routes::from_meta(
                    &self.meta.data,
                    self.meta.repo.type_set.as_ref(),
                )),
                self.redact,
            ),
        }
    }

    /// The VCS revision of the application, read from the parsed metadata.
    fn app_revision(&self) -> String {
        self.meta.data.revision.clone()
    }

    fn deployment(&self, service: &str) -> Deployment {
        let services: HashMap<String, service_discovery::Location> = self
            .service_urls
            .iter()
            .map(|(name, base_url)| {
                (
                    name.clone(),
                    service_discovery::Location {
                        base_url: base_url.clone(),
                        auth_methods: vec![noop_auth()],
                    },
                )
            })
            .collect();

        Deployment {
            deploy_id: self.deploy_id.clone(),
            revision: self.app_revision(),
            deployed_at: self.deployed_at,
            dynamic_experiments: Vec::new(),
            hosted_gateways: self.hosted_gateways.clone(),
            hosted_services: vec![HostedService {
                name: service.to_string(),
                worker_threads: None,
                log_config: None,
                // Its gateway program's, if it hosts one, names and
                // captures the requests it hands the service by them.
                routes: self
                    .declared_routes()
                    .services
                    .get(service)
                    .cloned()
                    .unwrap_or_default(),
                // Local Pub/Sub is pulled.
                push_socket: None,
                // The main process's; a Worker's is set by `for_worker`.
                worker: None,
            }],
            auth_methods: vec![noop_auth()],
            observability: Some(self.observability()),
            service_discovery: Some(ServiceDiscovery {
                services,
                ..Default::default()
            }),
            // Locally, gateways forward through the runtime proxy, as the
            // services call.
            gateway_program: None,
            graceful_shutdown: Some(GracefulShutdown {
                total: Some(proto_duration(self.shutdown.total)),
                shutdown_hooks: Some(proto_duration(self.shutdown.shutdown_hooks)),
                handlers: Some(proto_duration(self.shutdown.handlers)),
            }),
            metrics: declared_metrics(&self.meta.data),
            reqctx_fields: self.reqctx_fields(),
            // Not read by a process: the run starts each Worker itself.
            hosted_workers: Vec::new(),
            egress_readiness: None,
        }
    }

    /// The Request Context fields the process is told of: the app's, and
    /// under test Encore's own, the id of the test a request is made for
    /// (`encore_telemetry::propagation::TEST_FIELD`). It travels as a field
    /// the app declares would, on calls and on messages, and is on the spans
    /// of everything the test causes.
    fn reqctx_fields(&self) -> Vec<encore_lib::runtimepb::ReqctxField> {
        let mut fields = declared_reqctx_fields(&self.meta.data);
        if self.env.env_type == EnvType::Test {
            fields.push(encore_lib::runtimepb::ReqctxField {
                name: encore_telemetry::propagation::TEST_FIELD.to_string(),
                pubsub: true,
                trace: true,
            });
            fields.sort_by(|a, b| a.name.cmp(&b.name));
        }
        fields
    }

    /// Like [`deployment`](Self::deployment) but hosts every gateway declared in
    /// the metadata, and `only` of its services, or every service when `None`,
    /// for test mode and `encore exec`.
    fn deployment_hosting(&self, only: Option<&str>) -> Deployment {
        let services: HashMap<String, service_discovery::Location> = self
            .service_urls
            .iter()
            .map(|(name, base_url)| {
                (
                    name.clone(),
                    service_discovery::Location {
                        base_url: base_url.clone(),
                        auth_methods: vec![noop_auth()],
                    },
                )
            })
            .collect();

        let resources = self.meta.data.resources.as_ref();
        let declared = self.declared_routes();
        let hosted_services: Vec<HostedService> = resources
            .map(|r| {
                let mut names: Vec<&String> = r
                    .services
                    .keys()
                    .filter(|n| only.is_none_or(|only| only == n.as_str()))
                    .collect();
                // By name, with the first service, if any, ahead of the rest.
                names.sort_by_key(|n| (Some(n.as_str()) != self.first_service.as_deref(), *n));
                names
                    .into_iter()
                    .map(|n| HostedService {
                        name: n.clone(),
                        worker_threads: None,
                        log_config: None,
                        routes: declared.services.get(n).cloned().unwrap_or_default(),
                        push_socket: None,
                        worker: None,
                    })
                    .collect()
            })
            .unwrap_or_default();

        let mut hosted_gateways: Vec<String> = resources
            .map(|r| {
                let mut names: Vec<String> = r.gateways.keys().cloned().collect();
                names.sort();
                names
            })
            .unwrap_or_default();
        // Honor any gateways set explicitly via `host_gateway`.
        for g in &self.hosted_gateways {
            if !hosted_gateways.contains(g) {
                hosted_gateways.push(g.clone());
            }
        }

        Deployment {
            deploy_id: self.deploy_id.clone(),
            revision: self.app_revision(),
            deployed_at: self.deployed_at,
            dynamic_experiments: Vec::new(),
            hosted_gateways,
            hosted_services,
            auth_methods: vec![noop_auth()],
            observability: Some(self.observability()),
            service_discovery: Some(ServiceDiscovery {
                services,
                ..Default::default()
            }),
            // Locally, gateways forward through the runtime proxy, as the
            // services call.
            gateway_program: None,
            graceful_shutdown: Some(GracefulShutdown {
                total: Some(proto_duration(self.shutdown.total)),
                shutdown_hooks: Some(proto_duration(self.shutdown.shutdown_hooks)),
                handlers: Some(proto_duration(self.shutdown.handlers)),
            }),
            metrics: declared_metrics(&self.meta.data),
            reqctx_fields: self.reqctx_fields(),
            // Not read by a process: the run starts each Worker itself.
            hosted_workers: Vec::new(),
            egress_readiness: None,
        }
    }
}

/// The service whose code a process started in `dir` runs: the one whose root
/// directory holds `dir`, the innermost where one service's root is inside
/// another's. `None` outside every service, such as at the app root.
///
/// `encore test` runs each service's tests in its root directory, and test
/// runners keep or narrow that (`go test` runs a package's tests in the
/// package's directory, `cargo test` in the crate's), so a test process's
/// directory names the service it tests. An `encore exec`'d command's is where
/// it was run from.
pub(crate) fn service_at(meta: &AppProto, app_root: &Path, dir: &Path) -> Option<String> {
    let resources = meta.data.resources.as_ref()?;
    let index = meta.repo.source_index.as_ref()?;
    let canonical =
        |path: &Path| encore_lib::paths::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = canonical(&app_root.join(dir));
    resources
        .services
        .values()
        .filter_map(|svc| {
            let root = svc.def.as_ref()?.root_dir.as_ref()?;
            // Relative to the app root when the index has been rebased onto it.
            let root = canonical(&app_root.join(source_index::resolve(index, root)?));
            dir.starts_with(&root)
                .then(|| (root.components().count(), svc.name.clone()))
        })
        .max()
        .map(|(_, name)| name)
}

/// Whether service `service` declares a secret `name` of its own.
pub(crate) fn declares_own_secret(meta: &metapb::Data, service: &str, name: &str) -> bool {
    meta.resources.as_ref().is_some_and(|resources| {
        resources
            .secrets
            .values()
            .any(|secret| is_own_secret(secret, service, name))
    })
}

fn is_own_secret(secret: &metapb::Secret, service: &str, name: &str) -> bool {
    use metapb::secret::Scope;
    secret.name == name
        && matches!(&secret.scope, Some(Scope::Local(own)) if own.service == service)
}

/// Whether the app declares `name` as a shared secret.
fn declares_shared_secret(meta: &metapb::Data, name: &str) -> bool {
    use metapb::secret::Scope;
    meta.resources
        .as_ref()
        .and_then(|resources| resources.secrets.get(name))
        .is_some_and(|secret| matches!(&secret.scope, Some(Scope::Shared(_)) | None))
}

/// The services the shared or global secret `name` is given to: `["*"]` for a
/// global one, the services whose code reads it (sorted) for a shared one, and
/// none for a name the app does not declare as either.
fn shared_secret_readers(meta: &metapb::Data, name: &str) -> Vec<String> {
    use metapb::secret::Scope;
    let Some(resources) = meta.resources.as_ref() else {
        return Vec::new();
    };
    let Some(secret) = resources.secrets.get(name) else {
        return Vec::new();
    };
    match &secret.scope {
        Some(Scope::Global(_)) => vec![encore_lib::runtimepb::EVERY_SERVICE.to_string()],
        Some(Scope::Shared(_)) | None => {
            let mut readers: Vec<String> = resources
                .services
                .values()
                .filter(|svc| {
                    svc.def
                        .as_ref()
                        .and_then(|def| def.resource_usage.as_ref())
                        .is_some_and(|usage| usage.secrets.iter().any(|s| s.secret == name))
                })
                .map(|svc| svc.name.clone())
                .collect();
            readers.sort();
            readers
        }
        Some(Scope::Local(_)) => Vec::new(),
    }
}

/// The routes a local run hands out of `routes`, as derived: as they are when
/// it redacts, and otherwise with Sensitive Values recorded as sent. The one
/// place a local run strips them.
pub(crate) fn handed_routes(routes: Arc<MetaRoutes>, redact: bool) -> Arc<MetaRoutes> {
    match redact {
        true => routes,
        false => Arc::new((*routes).clone().recorded_as_sent()),
    }
}

/// The metrics `meta` declares, by exported name, with what an instrument
/// registered without them takes of the declaration. A local run hands them
/// to its services in the runtime config; an image bakes them into its
/// container spec.
pub(crate) fn declared_metrics(meta: &metapb::Data) -> Vec<encore_lib::runtimepb::Metric> {
    use metapb::metric::Kind;
    let Some(resources) = meta.resources.as_ref() else {
        return Vec::new();
    };
    let mut metrics: Vec<_> = resources
        .metrics
        .values()
        .map(|m| encore_lib::runtimepb::Metric {
            encore_name: m.name.clone(),
            services: Vec::new(),
            unit: m.unit.clone().unwrap_or_default(),
            description: m.description.clone().unwrap_or_default(),
            buckets: match &m.kind {
                Some(Kind::Histogram(h)) => h.buckets.clone(),
                _ => Vec::new(),
            },
        })
        .collect();
    metrics.sort_by(|a, b| a.encore_name.cmp(&b.encore_name));
    metrics
}

/// The Request Context fields `meta` declares, by name, with how each
/// travels. Every process gets them all, so a field it only binds by name
/// travels as declared: a local run hands them to its services in the
/// runtime config; an image bakes them into its container spec.
pub(crate) fn declared_reqctx_fields(
    meta: &metapb::Data,
) -> Vec<encore_lib::runtimepb::ReqctxField> {
    let Some(resources) = meta.resources.as_ref() else {
        return Vec::new();
    };
    let mut fields: Vec<_> = resources
        .context_fields
        .values()
        .map(|f| encore_lib::runtimepb::ReqctxField {
            name: f.name.clone(),
            pubsub: f.pubsub,
            trace: f.trace,
        })
        .collect();
    fields.sort_by(|a, b| a.name.cmp(&b.name));
    fields
}

/// Maps an Encore resource name to a valid NSQ topic/channel name.
///
/// Names that are already valid (`[.a-zA-Z0-9_-]`, 1..=64 chars) pass through
/// unchanged; anything else is replaced by a deterministic hash, mirroring the
/// Go daemon's `ensureValidNSQName`. This guards the rare name the runtime's NSQ
/// client would otherwise reject (and panic on). The pre-creation of channels in
/// [`resources`](super::resources) uses this same mapping so the names agree.
pub(crate) fn ensure_valid_nsq_name(name: &str) -> String {
    use std::hash::{Hash, Hasher};

    fn valid(name: &str) -> bool {
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }

    if valid(name) {
        return name.to_string();
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    name.hash(&mut hasher);
    format!("enc_{:016x}", hasher.finish())
}

/// Wraps a single set of provisioned resources into a `RuntimeConfig` "delta"
/// carrying only `infra.resources` (no environment/deployment). `encore test`
/// test mode sends one such delta per provisioned resource instance; the runtime
/// merges the cluster it carries into the manager serving that logical resource.
pub(crate) fn delta_with_resources(resources: infrastructure::Resources) -> RuntimeConfig {
    RuntimeConfig {
        environment: None,
        infra: Some(Infrastructure {
            resources: Some(resources),
            credentials: Some(infrastructure::Credentials {
                client_certs: Vec::new(),
                sql_roles: Vec::new(),
                redis_roles: Vec::new(),
                clickhouse_users: Vec::new(),
            }),
        }),
        deployment: None,
        encore_platform: None,
    }
}

/// The public base URL of a bucket's objects under `prefix`, given `base`,
/// that of the objects above it. The runtime appends only an object's key to
/// a public base URL, so a key prefix of the bucket's must be in it.
pub(crate) fn public_base_url_under(base: &str, prefix: &str) -> String {
    let base = base.trim_end_matches('/');
    match prefix.trim_matches('/') {
        "" => base.to_string(),
        prefix => format!("{base}/{prefix}"),
    }
}

/// The runtime config of the declared `bucket` served by the local
/// object-storage emulator, whose public objects are under `public_base`:
/// whether it keeps versions and its default class as declared.
fn local_bucket(
    bucket: &metapb::Bucket,
    public_base: &str,
    key_prefix: Option<String>,
) -> RuntimeBucket {
    let public_base_url = bucket.public.then(|| {
        public_base_url_under(
            &format!("{public_base}/{}", bucket.name),
            key_prefix.as_deref().unwrap_or(""),
        )
    });
    RuntimeBucket {
        rid: format!("bucket:{}", bucket.name),
        encore_name: bucket.name.clone(),
        cloud_name: bucket.name.clone(),
        key_prefix,
        public_base_url,
        versioned: Some(bucket.versioned),
        default_storage_class: runtime_storage_class(bucket),
    }
}

/// The runtime config's default class for the declared `bucket`.
fn runtime_storage_class(bucket: &metapb::Bucket) -> i32 {
    use encore_lib::runtimepb::bucket::StorageClass as Runtime;
    use metapb::bucket::StorageClass as Declared;
    let class = match Declared::try_from(bucket.storage_class) {
        // Standard is also what an undeclared class is: the provider's.
        Ok(Declared::Standard) | Err(_) => Runtime::Unspecified,
        Ok(Declared::Infrequent) => Runtime::Infrequent,
        Ok(Declared::Cold) => Runtime::Cold,
        Ok(Declared::Auto) => Runtime::Auto,
    };
    class as i32
}

/// Builds a runtime-config delta for a single bucket served by the local
/// object-storage emulator at `endpoint`. `key_prefix` isolates the bucket's
/// objects under a prefix (`encore test` per-instance isolation); `None` uses
/// the bucket's own objects. `rid_label` distinguishes the cluster rid for
/// diagnostics (e.g. `test:<instance>`).
pub(crate) fn bucket_delta(
    bucket: &metapb::Bucket,
    endpoint: &str,
    public_base_url: &str,
    key_prefix: Option<String>,
    rid_label: &str,
) -> RuntimeConfig {
    let public_base = public_base_url.trim_end_matches('/');
    let cluster = BucketCluster {
        rid: format!("bucket-cluster:{rid_label}"),
        buckets: vec![local_bucket(bucket, public_base, key_prefix)],
        provider: Some(bucket_cluster::Provider::Gcs(bucket_cluster::Gcs {
            endpoint: Some(endpoint.to_string()),
            anonymous: true,
            local_sign: Some(local_sign_options(public_base_url.to_string())),
        })),
    };
    delta_with_resources(infrastructure::Resources {
        bucket_clusters: vec![cluster],
        ..Default::default()
    })
}

/// The per-instance cloud (NSQ) name for a pubsub topic/subscription: the Encore
/// name suffixed with the instance id, then mapped to a valid NSQ name. Applying
/// [`ensure_valid_nsq_name`] to the *suffixed* name keeps it deterministic and
/// within NSQ's length limit, so a topic instance and its subscription instances
/// agree on names.
pub(crate) fn test_nsq_name(encore_name: &str, instance_id: &str) -> String {
    ensure_valid_nsq_name(&format!("{encore_name}__{instance_id}"))
}

/// Builds a runtime-config delta for a single pubsub topic on the local NSQ
/// server at `host`. The caller supplies the cloud (NSQ) name — suffixed per
/// instance in `encore test`, the plain mapped name in `encore exec` — and a
/// `rid_label` distinguishing the cluster rid for diagnostics.
pub(crate) fn pubsub_topic_delta(
    topic: &metapb::PubSubTopic,
    cloud_name: String,
    host: &str,
    rid_label: &str,
) -> RuntimeConfig {
    let encore_name = &topic.name;
    let cluster = PubSubCluster {
        rid: format!("pubsub-cluster:{rid_label}"),
        topics: vec![PubSubTopic {
            rid: format!("topic:{encore_name}"),
            encore_name: encore_name.to_string(),
            cloud_name,
            delivery_guarantee: topic.delivery_guarantee,
            ordered: topic.ordered,
            payload_redaction: encore_parser::pubsub_schema::redaction(topic),
            provider_config: None,
        }],
        subscriptions: Vec::new(),
        provider: Some(pub_sub_cluster::Provider::Nsq(pub_sub_cluster::Nsq {
            hosts: vec![host.to_string()],
        })),
    };
    delta_with_resources(infrastructure::Resources {
        pubsub_clusters: vec![cluster],
        ..Default::default()
    })
}

/// Builds a runtime-config delta for a single pubsub subscription on the local
/// NSQ server at `host`. The caller supplies the topic/subscription cloud (NSQ)
/// names — using the same naming scheme as the matching topic delta so the
/// subscription reaches its topic — and a `rid_label` for diagnostics. Include
/// the topic config so subscribers know whether the topic is ordered without
/// publishing to or separately resolving the topic first.
pub(crate) fn pubsub_subscription_delta(
    sub: &metapb::PubSubSubscription,
    topic: &metapb::PubSubTopic,
    topic_cloud_name: String,
    subscription_cloud_name: String,
    host: &str,
    rid_label: &str,
) -> RuntimeConfig {
    let cluster = PubSubCluster {
        rid: format!("pubsub-cluster:{rid_label}"),
        topics: vec![PubSubTopic {
            rid: format!("topic:{}", sub.topic),
            encore_name: sub.topic.clone(),
            cloud_name: topic_cloud_name.clone(),
            delivery_guarantee: topic.delivery_guarantee,
            ordered: topic.ordered,
            payload_redaction: None,
            provider_config: None,
        }],
        subscriptions: vec![pubsub_subscription_config(
            sub,
            topic_cloud_name,
            subscription_cloud_name,
            Some(topic),
        )],
        provider: Some(pub_sub_cluster::Provider::Nsq(pub_sub_cluster::Nsq {
            hosts: vec![host.to_string()],
        })),
    };
    delta_with_resources(infrastructure::Resources {
        pubsub_clusters: vec![cluster],
        ..Default::default()
    })
}

/// Builds a runtime-config subscription entry from its parsed metadata,
/// carrying the delivery parameters (owning service, ack deadline, retry
/// policy, max concurrency) so the runtime needs no metadata of its own.
/// Metadata durations are nanosecond counts; zero means unset.
fn pubsub_subscription_config(
    sub: &metapb::PubSubSubscription,
    topic_cloud_name: String,
    subscription_cloud_name: String,
    topic: Option<&metapb::PubSubTopic>,
) -> PubSubSubscription {
    PubSubSubscription {
        rid: format!("subscription:{}:{}", sub.topic, sub.name),
        topic_encore_name: sub.topic.clone(),
        subscription_encore_name: sub.name.clone(),
        topic_cloud_name,
        subscription_cloud_name,
        push_only: false,
        service_name: sub
            .def
            .as_ref()
            .map(|d| d.service_name.clone())
            .unwrap_or_default(),
        // Which process of the service consumes it.
        worker: sub.def.as_ref().and_then(|d| d.worker.clone()),
        payload_redaction: topic.and_then(encore_parser::pubsub_schema::redaction),
        ack_deadline: (sub.ack_deadline > 0).then(|| nanos_to_proto_duration(sub.ack_deadline)),
        retry_policy: sub
            .retry_policy
            .as_ref()
            .map(|r| pub_sub_subscription::RetryPolicy {
                min_backoff: Some(nanos_to_proto_duration(r.min_backoff)),
                max_backoff: Some(nanos_to_proto_duration(r.max_backoff)),
                max_attempts: crate::daemon::infra::pubsub::max_attempts(sub).into(),
            }),
        max_concurrency: sub.max_concurrency,
        provider_config: None,
    }
}

/// The names the local Redis server holds a database for, sorted: the app's
/// Redis databases, which include the cache clusters of the SDKs that still
/// declare those.
pub(crate) fn redis_names(resources: &metapb::Resources) -> Vec<&str> {
    let mut names: Vec<&str> = resources
        .redis_databases
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    names
}

/// The prefix a run stores the keys of the Redis database `name` under.
pub(crate) fn redis_key_prefix(name: &str) -> String {
    format!("{name}/")
}

/// The app's Redis databases, sorted by name, each with whether it is
/// persistent: storage, whose keys the local server must never evict as it
/// does a cache's.
pub(crate) fn redis_databases(resources: &metapb::Resources) -> Vec<(String, bool)> {
    let mut databases: Vec<(String, bool)> = resources
        .redis_databases
        .values()
        .map(|db| {
            let persistent = db.def.as_ref().is_some_and(|def| def.persistent);
            (db.name.clone(), persistent)
        })
        .collect();
    databases.sort();
    databases
}

/// Where on the local Redis server a cache cluster's keys are.
pub(crate) enum RedisPlace<'a> {
    /// Among the other clusters' keys, in a logical database and under a key
    /// prefix: where a run keeps them, which `encore exec` mirrors.
    Shared {
        database_idx: i32,
        key_prefix: String,
    },
    /// In a namespace of the server, of that name: a state of its own, which
    /// is how `encore test` gives each test its own instance.
    Namespace(&'a str),
}

/// Builds a runtime-config delta for a single cache cluster served by the
/// local Redis server at `host` (`host:port`), with its keys at `place` and a
/// `rid_label` distinguishing the cluster rid for diagnostics.
///
/// Built directly rather than through [`delta_with_resources`]: the database's
/// read-write pool references a role, and the runtime connects through pools
/// only, so the delta must carry that role in its credentials.
pub(crate) fn cache_cluster_delta(
    encore_name: &str,
    host: &str,
    place: RedisPlace<'_>,
    rid_label: &str,
) -> RuntimeConfig {
    let role_rid = format!("redis-role:{rid_label}");
    let (database_idx, key_prefix, auth) = match place {
        // No `auth`: the local server takes none.
        RedisPlace::Shared {
            database_idx,
            key_prefix,
        } => (database_idx, Some(key_prefix), None),
        // The server moves a connection to the namespace it authenticates as
        // the user of, whatever the password — but a client only
        // authenticates if it has one to give.
        RedisPlace::Namespace(name) => (
            0,
            None,
            Some(redis_role::Auth::Acl(redis_role::AuthAcl {
                username: name.to_string(),
                password: Some(embedded_secret("local")),
            })),
        ),
    };
    let cluster = RedisCluster {
        rid: format!("redis-cluster:{rid_label}"),
        servers: vec![RedisServer {
            rid: format!("redis-server:{rid_label}"),
            host: host.to_string(),
            kind: ServerKind::Primary as i32,
            tls_config: None,
        }],
        databases: vec![RedisDatabase {
            rid: format!("redis-db:{encore_name}"),
            encore_name: encore_name.to_string(),
            database_idx,
            key_prefix,
            conn_pools: vec![RedisConnectionPool {
                is_readonly: false,
                role_rid: role_rid.clone(),
                // Zero means the runtime's own defaults.
                min_connections: 0,
                max_connections: 0,
            }],
        }],
        // A real server the daemon runs, not an in-process fallback for the
        // runtime to start on its own.
        in_memory: false,
    };
    RuntimeConfig {
        environment: None,
        infra: Some(Infrastructure {
            resources: Some(infrastructure::Resources {
                redis_clusters: vec![cluster],
                ..Default::default()
            }),
            credentials: Some(infrastructure::Credentials {
                client_certs: Vec::new(),
                sql_roles: Vec::new(),
                // The role must exist for the pool that references it, with
                // or without `auth`.
                redis_roles: vec![RedisRole {
                    rid: role_rid,
                    client_cert_rid: None,
                    auth,
                }],
                clickhouse_users: Vec::new(),
            }),
        }),
        deployment: None,
        encore_platform: None,
    }
}

/// Converts a nanosecond count from the parsed metadata into a proto Duration.
fn nanos_to_proto_duration(nanos: i64) -> ProtoDuration {
    ProtoDuration {
        seconds: nanos / 1_000_000_000,
        nanos: (nanos % 1_000_000_000) as i32,
    }
}

/// Builds a service-auth method that performs no authentication, as used for
/// local runs where there are no platform signing keys.
fn noop_auth() -> ServiceAuth {
    ServiceAuth {
        auth_method: Some(service_auth::AuthMethod::Noop(service_auth::NoopAuth {})),
    }
}

/// Embeds a plaintext secret value directly in the config. This is only safe
/// for local development.
fn embedded_secret(value: &str) -> SecretData {
    SecretData {
        source: Some(secret_data::Source::Embedded(value.as_bytes().to_vec())),
        encoding: secret_data::Encoding::None as i32,
        sub_path: None,
    }
}

/// A secret sourced from an environment variable resolved by the runtime, so the
/// daemon never materializes it. Used for remapped-resource credentials.
fn env_secret(env: &str) -> SecretData {
    SecretData {
        source: Some(secret_data::Source::Env(env.to_string())),
        encoding: secret_data::Encoding::None as i32,
        sub_path: None,
    }
}

/// The variable an environment-variable reference (`$NAME` or `${NAME}`)
/// names, or `None` for a value that is not a reference.
fn env_ref(value: &str) -> Option<&str> {
    value
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
        .or_else(|| value.strip_prefix('$'))
}

/// Builds a single-bucket cluster for the declared `bucket` remapped by
/// `binding`: the binding says where it is, the declaration whether it keeps
/// versions and its default class.
fn remapped_bucket_cluster(bucket: &metapb::Bucket, binding: &BucketBinding) -> BucketCluster {
    let encore_name = bucket.name.as_str();
    let (cloud_name, key_prefix, public_base_url, provider) = match binding {
        BucketBinding::Gcs {
            cloud_name,
            endpoint,
            anonymous,
            key_prefix,
            public_base_url,
        } => (
            cloud_name.clone(),
            key_prefix.clone(),
            public_base_url.clone(),
            bucket_cluster::Provider::Gcs(bucket_cluster::Gcs {
                endpoint: endpoint.clone(),
                anonymous: *anonymous,
                // Real GCS signs with the resolved service account, not a
                // throwaway local key.
                local_sign: None,
            }),
        ),
        BucketBinding::S3 {
            cloud_name,
            region,
            endpoint,
            key_prefix,
            public_base_url,
            access_key_id,
            secret_access_key,
            force_path_style,
        } => (
            cloud_name.clone(),
            key_prefix.clone(),
            public_base_url.clone(),
            bucket_cluster::Provider::S3(bucket_cluster::S3 {
                region: region.clone(),
                endpoint: endpoint.clone(),
                // A reference is the process's to resolve, in its own
                // environment: the daemon's may not have it, or have another.
                access_key_id: access_key_id
                    .as_deref()
                    .filter(|id| env_ref(id).is_none())
                    .map(str::to_string),
                access_key_id_data: access_key_id.as_deref().and_then(env_ref).map(env_secret),
                secret_access_key: secret_access_key.as_ref().map(|s| env_secret(&s.env)),
                force_path_style: *force_path_style,
            }),
        ),
    };

    BucketCluster {
        rid: format!("bucket-cluster:{encore_name}"),
        buckets: vec![RuntimeBucket {
            rid: format!("bucket:{encore_name}"),
            encore_name: encore_name.to_string(),
            cloud_name,
            key_prefix,
            public_base_url,
            versioned: Some(bucket.versioned),
            default_storage_class: runtime_storage_class(bucket),
        }],
        provider: Some(provider),
    }
}

/// TLS that is required but, with no CA configured for local dev, doesn't
/// check the server's certificate: libpq's `sslmode=require`.
fn unverified_tls() -> TlsConfig {
    TlsConfig {
        server_ca_cert: None,
        disable_tls_hostname_verification: true,
        disable_ca_validation: true,
        require_tls: true,
    }
}

/// Builds the external SQL cluster (and its role) for a remapped database.
fn external_sql_cluster(encore_name: &str, binding: &SqlBinding) -> (SqlCluster, SqlRole) {
    let SqlBinding::Postgres {
        host,
        database,
        user,
        password,
        sslmode,
    } = binding;

    let cluster_rid = format!("cluster:{encore_name}");
    let username = user.clone().unwrap_or_else(|| "postgres".to_string());
    let role_rid = format!("role:{cluster_rid}:{username}");
    let role = SqlRole {
        rid: role_rid.clone(),
        username,
        password: Some(match password {
            Some(SqlPassword::Env(secret)) => env_secret(&secret.env),
            Some(SqlPassword::Value(password)) => embedded_secret(password),
            None => embedded_secret(""),
        }),
        client_cert_rid: None,
        ..Default::default()
    };

    let tls_config = match sslmode {
        Some(SslMode::Require) => Some(unverified_tls()),
        Some(SslMode::Disable) | None => None,
    };

    let cluster = SqlCluster {
        rid: cluster_rid,
        servers: vec![SqlServer {
            rid: format!("server:{encore_name}"),
            host: host.clone(),
            kind: ServerKind::Primary as i32,
            tls_config,
        }],
        databases: vec![SqlDatabase {
            rid: format!("db:{encore_name}"),
            encore_name: encore_name.to_string(),
            cloud_name: database.clone(),
            conn_pools: vec![SqlConnectionPool {
                is_readonly: false,
                role_rid,
                min_connections: 0,
                max_connections: 0,
                service_roles: Default::default(),
            }],
        }],
    };
    (cluster, role)
}

/// Gives `cfg`'s process `shutdown`, when it has one, as its graceful
/// shutdown's total.
fn stop_within(cfg: &mut RuntimeConfig, shutdown: Option<Duration>) {
    let graceful = cfg
        .deployment
        .as_mut()
        .and_then(|d| d.graceful_shutdown.as_mut());
    if let (Some(total), Some(graceful)) = (shutdown, graceful) {
        graceful.total = Some(proto_duration(total));
    }
}

/// Converts a [`std::time::Duration`] into its protobuf representation.
fn proto_duration(d: Duration) -> ProtoDuration {
    ProtoDuration {
        seconds: d.as_secs() as i64,
        nanos: d.subsec_nanos() as i32,
    }
}

/// Converts a [`SystemTime`] into a protobuf [`Timestamp`].
fn to_timestamp(t: SystemTime) -> Timestamp {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => Timestamp {
            seconds: d.as_secs() as i64,
            nanos: d.subsec_nanos() as i32,
        },
        Err(e) => {
            // `t` is before the epoch; the error carries the magnitude.
            let d = e.duration();
            Timestamp {
                seconds: -(d.as_secs() as i64),
                nanos: -(d.subsec_nanos() as i32),
            }
        }
    }
}

/// The dummy service-account id embedded for local-dev signing (not a real account).
const LOCAL_SIGN_ACCESS_ID: &str = "dummy-sa@encore.local";

/// Builds the local-dev signing options, matching the Go daemon: a dummy
/// service-account id plus a throwaway private key, used by the SDK to mint
/// presigned URLs that resolve against the emulator under `base_url`.
fn local_sign_options(base_url: String) -> bucket_cluster::gcs::LocalSignOptions {
    bucket_cluster::gcs::LocalSignOptions {
        base_url,
        access_id: LOCAL_SIGN_ACCESS_ID.to_string(),
        private_key: reverse_string(DUMMY_PRIVATE_KEY_REVERSED),
    }
}

/// Reverses a string by Unicode scalar values (port of Go's `reverseString`).
fn reverse_string(s: &str) -> String {
    s.chars().rev().collect()
}

/// A throwaway 2048-bit RSA private key, used only to sign local-dev presigned
/// URLs — never a real secret. Stored reversed (`tail -r pk.pem | rev`) to
/// avoid tripping secret scanners, exactly like the Go daemon; `reverse_string`
/// restores the PEM.
const DUMMY_PRIVATE_KEY_REVERSED: &str = r"-----YEK ETAVIRP DNE-----
=AOz3eEM5xAe/71Tfx3sQNkW
4FXBCChkppSrCoQnR6pBeP31wu0S0UTTNDhNmSYcerdSFbRhyZOzNRnhF9o1h5D5
+gKkhRZkC33z5+0p8aWwOVWJY8MDycHwvEYvtwcXLNZBHI8L8++mhp0uFz5c5sNM
pPRyurcUY36iDzx7hAJcAGoAvXJwVzTmzXBZtvFPs6Alc5gHti2W1l2bz2mwOV77
BA9xAW4R6EHVTnqaoXvxvocW5Z9I0ecJzx0NPfkXBriW1lNclAnkoRAYqziasa6C
WIxePQ2VRFbnLu7XR1M/xqg00GHFV0fTlNPo95lC6tl0PAdoupOX1lwjH3rQnTkB
Y4BgBKQQJ8F0PPTSMAvyK1bcHP2Iob8UFxyHuPOm11aHYwM4VZvmHm8jX/8vz4eb
6kbNbEkWzfJbbEen/EJLR1XtzvTdjs9bQnJvhQMZmPGzQalqHcVuilQX+PFV4ezM
A23w1HCIq6vZqXLO8rXhe8S5hImwVSAKq6TK5dlYPOTIBp66lCQgBKwjkcQcX7tq
mr44FuVB7hqBMfnCB0kKcs1SuYgmfUQE41JGInsqjdpaFOwzQi4Jcx7TK44p9vn2
ik6i/hN7JSVA8kMImWIxtL18uVC/Rg0RpM2vcjd+pfgUDifZ1FVYCiL3WlEzDBlZ
bSmYdd57T70mEEiuV8QmGiIRrk6kZAMP4CQgBKQ4mIYJX2RJQ1j0V+iXwY/bg+N5
DPEWLB0w6ReZapNy4DSEMD1zm6IWUuo3rGfCsSKUD0xFR/YkauO5Q+GI2gKvmj5V
MRiysBL/8PCBwKiFKo1MFjCUfbV/ks49/OJYSOi9WIJiXEg5Tm56BDTH6I8rNdU1
lGIimbKIuzEBWUHsyDQgBKQQ8O/PDCI/SJSPYjkxw1fpX022hUvVW9pvtmd6v0vX
M5kMBkT60IwTWhF0DoAx4Uyn4rlPiJy5TUwjC0po/aCRV+ug5C+wIRTCtVCpqRyz
GeB4U/3WXHmSulzK5Dw4ADfbWSP0dAbNNOaFI4y6u+acEl5MFt3GN/jieITLsZNK
X18B7zHj7LR2f5k3xiJJ/7uNFl8SCcnVquvEI1qslUSTLEPCNoiy5iX/VVTmVNwv
dUi92s5oFMyJOFW5joggeeQ55BN6EsjQTnj/XetnpPe5wf5vvptHg5HOcUjJPmIJ
vsGpMXoyCh3mzdQPMUJM9Ha8DKlACadqTjdid9ZsAAYLAEggCEAABMgAvulUiO2B
FkdtezbN/f5vpPbr4knO22xylfkUp5Uw0W/HxtntXXobF42guEEiie49zki5fPHK
vAMC7bOERRLV4v35Dd9QV/KFe0FxqEfm8bFDM6FoA4c0qnkDaKbMhdvxxs0wVFRm
BukfBCLOt+W/XyFhZvUKkxgbcOjXV7HRFQGI+GZnrf00qbCRNOCdlYLoYX1kf3pQ
eNY6o9ZCJxIDO+dUATCoP3tmP4hvonrjGfpek99D4Ye3+iDwg0AxDW+bt9qoRFew
VdOuGmooPaDDxn95q5IghRhrvrEaHpkN/EZiNEAJWQkZa9wkxGye5T9hMZRBjUkt
wGPTyf02fuGquCQABIoAAEgAjSggwcKBCSAAFEQAB0w9GikhqkgBNADABIQvEIIM
-----YEK ETAVIRP NIGEB-----";

#[cfg(test)]
mod tests {
    use super::*;
    use encore_lib::metapb::{Resources, Service, SqlDatabase as MetaSqlDatabase};
    use encore_lib::settings::SecretRef;

    #[test]
    fn a_subscription_s_attempts_are_the_runtime_s() {
        let config = |max_attempts| {
            let sub = metapb::PubSubSubscription {
                retry_policy: Some(metapb::pub_sub_subscription::RetryPolicy {
                    max_attempts,
                    ..Default::default()
                }),
                ..Default::default()
            };
            pubsub_subscription_config(&sub, "t".into(), "s".into(), None)
                .retry_policy
                .unwrap()
                .max_attempts
        };
        assert_eq!(config(1), 1);
        assert_eq!(config(5), 5);
        // Not said: the default, which is the broker's too.
        assert_eq!(config(0), 100);
    }

    #[test]
    fn subscription_delta_includes_topic_ordering_metadata() {
        for ordered in [false, true] {
            let topic = metapb::PubSubTopic {
                name: "orders".into(),
                delivery_guarantee: 1,
                ordered,
                ..Default::default()
            };
            let sub = metapb::PubSubSubscription {
                topic: "orders".into(),
                name: "processor".into(),
                ..Default::default()
            };
            for instance in [None, Some("test-instance")] {
                let (topic_cloud, sub_cloud) = match instance {
                    Some(id) => (test_nsq_name(&topic.name, id), test_nsq_name(&sub.name, id)),
                    None => (
                        ensure_valid_nsq_name(&topic.name),
                        ensure_valid_nsq_name(&sub.name),
                    ),
                };
                let delta = pubsub_subscription_delta(
                    &sub,
                    &topic,
                    topic_cloud.clone(),
                    sub_cloud.clone(),
                    "localhost:4150",
                    instance.unwrap_or("exec"),
                );
                let resources = delta.infra.unwrap().resources.unwrap();
                let cluster = &resources.pubsub_clusters[0];
                assert_eq!(cluster.topics.len(), 1);
                assert_eq!(cluster.subscriptions.len(), 1);
                let resolved_topic = &cluster.topics[0];
                let resolved_sub = &cluster.subscriptions[0];
                assert_eq!(resolved_topic.encore_name, sub.topic);
                assert_eq!(resolved_topic.cloud_name, topic_cloud);
                assert_eq!(resolved_topic.delivery_guarantee, topic.delivery_guarantee);
                assert_eq!(resolved_topic.ordered, ordered);
                assert_eq!(resolved_sub.topic_encore_name, resolved_topic.encore_name);
                assert_eq!(resolved_sub.topic_cloud_name, resolved_topic.cloud_name);
                assert_eq!(resolved_sub.subscription_cloud_name, sub_cloud);
            }
        }
    }

    /// Builds metadata with the given service and database names.
    fn meta_with(services: &[&str], databases: &[&str]) -> AppProto {
        let services = services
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
        let sql_databases = databases
            .iter()
            .map(|name| {
                (
                    name.to_string(),
                    MetaSqlDatabase {
                        name: name.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    services,
                    sql_databases,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// [`meta_with`], with secrets of the given scope (`"shared"`, `"global"`,
    /// or `"service:<name>"` for a service's own) and the (service, secret)
    /// pairs whose code reads the shared ones.
    fn meta_with_secrets(
        services: &[&str],
        secrets: &[(&str, &str)],
        reads: &[(&str, &str)],
    ) -> AppProto {
        use encore_lib::metapb::{ResourceUsage, Secret, SecretUsage, ServiceDef, secret};
        let mut meta = meta_with(services, &[]);
        let resources = meta.data.resources.as_mut().unwrap();
        for (name, scope) in secrets {
            // Keyed as the parser keys them: a service's own by service and name.
            let (key, scope) = match *scope {
                "global" => (
                    name.to_string(),
                    secret::Scope::Global(secret::GlobalScope {}),
                ),
                "shared" => (
                    name.to_string(),
                    secret::Scope::Shared(secret::SharedScope {}),
                ),
                own => {
                    let service = own.strip_prefix("service:").expect("a scope");
                    (
                        format!("{service}.{name}"),
                        secret::Scope::Local(secret::ServiceScope {
                            service: service.to_string(),
                        }),
                    )
                }
            };
            resources.secrets.insert(
                key,
                Secret {
                    name: name.to_string(),
                    scope: Some(scope),
                    ..Default::default()
                },
            );
        }
        for (svc, name) in reads {
            let def = resources
                .services
                .get_mut(*svc)
                .unwrap()
                .def
                .get_or_insert_with(ServiceDef::default);
            def.resource_usage
                .get_or_insert_with(ResourceUsage::default)
                .secrets
                .push(SecretUsage {
                    secret: name.to_string(),
                    ..Default::default()
                });
        }
        meta
    }

    fn conn(name: &str) -> SqlDatabaseConn {
        SqlDatabaseConn {
            encore_name: name.to_string(),
            cloud_name: name.to_string(),
            username: "postgres".to_string(),
            password: "pw".to_string(),
        }
    }

    #[test]
    fn builds_environment_and_hosted_service() {
        let meta = meta_with(&["users", "orders"], &[]);
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app123", "my-app"), "deploy1")
            .service_url("users", "http://127.0.0.1:9001")
            .service_url("orders", "http://127.0.0.1:9002")
            .for_service("users");

        let env = cfg.environment.expect("environment");
        assert_eq!(env.app_id, "app123");
        assert_eq!(env.app_slug, "my-app");
        assert_eq!(env.env_name, "local");
        assert_eq!(env.env_type, environment::Type::Development as i32);
        assert_eq!(env.cloud, environment::Cloud::Local as i32);

        let deployment = cfg.deployment.expect("deployment");
        assert_eq!(deployment.deploy_id, "deploy1");
        assert_eq!(deployment.hosted_services.len(), 1);
        assert_eq!(deployment.hosted_services[0].name, "users");

        // Service discovery covers all known services.
        let sd = deployment.service_discovery.expect("service discovery");
        assert_eq!(sd.services.len(), 2);
        assert_eq!(sd.services["orders"].base_url, "http://127.0.0.1:9002");

        // Graceful shutdown carries the defaults.
        let gs = deployment.graceful_shutdown.expect("graceful shutdown");
        assert_eq!(gs.total.unwrap().seconds, 10);
        assert_eq!(gs.handlers.unwrap().seconds, 2);

        // No databases declared -> no SQL infrastructure.
        let infra = cfg.infra.expect("infra");
        assert!(infra.resources.unwrap().sql_clusters.is_empty());

        // No telemetry receiver attached -> no telemetry collector.
        let obs = deployment.observability.expect("observability");
        assert!(obs.telemetry.is_none());
    }

    #[test]
    fn a_gateway_program_resolves_its_services_sensitive_endpoints() {
        let mut meta = meta_with(&["edge"], &[]);
        let service = meta
            .data
            .resources
            .as_mut()
            .unwrap()
            .services
            .get_mut("edge");
        service.unwrap().api_specs = vec![encore_lib::apipb::ApiSpec {
            spec: Some(encore_lib::apipb::api_spec::Spec::Http(
                encore_lib::apipb::HttpApi {
                    prefix: "/hooks".into(),
                    name: "Hooks".into(),
                    sensitive: true,
                    ..Default::default()
                },
            )),
        }];
        for redact in [true, false] {
            let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
                .telemetry_collector("http://127.0.0.1:4000")
                .redact(redact)
                .host_gateway("edge")
                .for_service("edge");

            let edge = encore_gateway::edge::EdgeConfig::from_runtime_config(&cfg);
            let endpoint = edge
                .routes
                .endpoint("edge", "POST", "/hooks/x")
                .expect("the service's route");
            assert_eq!(endpoint.name.as_deref(), Some("Hooks"));
            // A Sensitive Endpoint where the run redacts; recorded as sent
            // where it does not.
            assert_eq!(endpoint.capture.sensitive, redact);
            assert_eq!(endpoint.capture.request.is_none(), redact);
        }
    }

    #[test]
    fn test_and_exec_configs_record_sensitive_values_unless_they_redact() {
        let mut meta = meta_with(&["users"], &[]);
        let users = meta
            .data
            .resources
            .as_mut()
            .unwrap()
            .services
            .get_mut("users");
        users.unwrap().api_specs = vec![encore_lib::apipb::ApiSpec {
            spec: Some(encore_lib::apipb::api_spec::Spec::Http(
                encore_lib::apipb::HttpApi {
                    prefix: "/secret".into(),
                    name: "Secret".into(),
                    sensitive: true,
                    ..Default::default()
                },
            )),
        }];
        let sensitive = |cfg: RuntimeConfig| {
            let routes = &cfg.deployment.unwrap().hosted_services[0].routes;
            assert!(!routes.is_empty());
            routes.iter().all(|r| {
                let recording = r.endpoint.as_ref().and_then(|e| e.recording.as_ref());
                matches!(
                    recording,
                    Some(encore_lib::runtimepb::endpoint::Recording::Sensitive(_))
                )
            })
        };
        for redact in [false, true] {
            let generator = || {
                RuntimeConfigGenerator::new(&meta, EnvDesc::test("app", "app"), "d").redact(redact)
            };
            assert_eq!(sensitive(generator().for_tests()), redact, "test");
            assert_eq!(sensitive(generator().for_exec()), redact, "exec");
        }
    }

    #[test]
    fn telemetry_collector_configures_telemetry() {
        use encore_runtimecfg::observability::OtlpConfig;
        let meta = meta_with(&["users"], &[]);
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .telemetry_collector("http://127.0.0.1:4000")
            .for_service("users");
        let obs = cfg.deployment.unwrap().observability.unwrap();
        assert_eq!(obs.tracing, [local_collector("http://127.0.0.1:4000")]);
        assert!(obs.logs.is_empty());
        assert_eq!(
            encore_runtimecfg::sampling::head_for_observability(&obs).default_ratio(),
            1.0
        );
        let controls = obs.telemetry.unwrap();
        assert!(controls.capture_cache_keys && controls.record_credentials);
        assert_eq!(obs.metrics.len(), 1);
        assert_eq!(
            obs.metrics[0].otlp_destination(),
            obs.tracing[0].otlp_destination()
        );
        assert_eq!(
            obs.metrics[0].temporality(),
            metrics_provider::Temporality::Cumulative
        );
        assert_eq!(
            obs.metrics[0].collection_interval,
            Some(ProtoDuration {
                seconds: 5,
                nanos: 0
            })
        );
    }

    #[test]
    fn tests_export_no_metrics() {
        let meta = meta_with(&["users"], &[]);
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::test("app", "app"), "d")
            .telemetry_collector("http://127.0.0.1:4000")
            .for_tests();
        let obs = cfg.deployment.unwrap().observability.unwrap();
        assert!(!obs.tracing.is_empty());
        assert!(obs.metrics.is_empty());
    }

    #[test]
    fn head_sampling_configures_telemetry() {
        let meta = meta_with(&["users"], &[]);
        let head = encore_runtimecfg::sampling::head_from_spec(
            Some(0.25),
            [encore_runtimecfg::sampling::SamplingRuleSpec {
                ratio: 1.0,
                service: Some("users".into()),
                ..Default::default()
            }],
        )
        .unwrap();
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .telemetry_collector("http://127.0.0.1:4000")
            .head_sampling(head.clone())
            .for_service("users");
        let obs = cfg.deployment.unwrap().observability.unwrap();
        assert_eq!(obs.tracing[0].sampling_config, head.to_rules());
    }

    #[test]
    fn builds_sql_cluster_for_declared_databases() {
        let meta = meta_with(&["users"], &["users-db", "orders-db"]);
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .sql_cluster(
                "127.0.0.1:5432",
                [conn("users-db"), conn("orders-db"), conn("ignored")],
            )
            .for_service("users");

        let infra = cfg.infra.expect("infra");
        let resources = infra.resources.expect("resources");
        assert_eq!(resources.sql_clusters.len(), 1);

        let cluster = &resources.sql_clusters[0];
        assert_eq!(cluster.servers.len(), 1);
        assert_eq!(cluster.servers[0].host, "127.0.0.1:5432");
        assert_eq!(cluster.servers[0].kind, ServerKind::Primary as i32);

        // Only the two declared databases are emitted (the unknown "ignored"
        // connection is dropped), sorted by name.
        let names: Vec<&str> = cluster
            .databases
            .iter()
            .map(|db| db.encore_name.as_str())
            .collect();
        assert_eq!(names, ["orders-db", "users-db"]);

        // The shared superuser is deduplicated into a single role, embedded in
        // the credentials and referenced by every connection pool.
        let creds = infra.credentials.expect("credentials");
        assert_eq!(creds.sql_roles.len(), 1);
        let role = &creds.sql_roles[0];
        assert_eq!(role.username, "postgres");
        assert_eq!(
            role.password.as_ref().unwrap().source,
            Some(secret_data::Source::Embedded(b"pw".to_vec()))
        );
        for db in &cluster.databases {
            assert_eq!(db.conn_pools[0].role_rid, role.rid);
        }
    }

    #[test]
    fn a_cluster_reached_over_tls_is_given_to_the_process_with_it() {
        let meta = meta_with(&["users"], &["users-db"]);
        let server = |host: &str, tls: bool| {
            let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
                .sql_tls(tls)
                .sql_cluster(host, [conn("users-db")])
                .for_service("users");
            cfg.infra.unwrap().resources.unwrap().sql_clusters[0].servers[0].clone()
        };

        let tls = server("db.example.com:5432", true).tls_config.expect("TLS");
        assert!(tls.disable_ca_validation && tls.disable_tls_hostname_verification);
        // Required: a server that doesn't offer TLS is refused, not reached
        // in plaintext.
        assert!(tls.require_tls);
        assert_eq!(server("db.example.com:5432", false).tls_config, None);
        // Postgres has no TLS over a unix socket.
        assert_eq!(server("/var/run/postgresql", true).tls_config, None);
    }

    fn meta_with_buckets(buckets: &[(&str, bool)]) -> AppProto {
        use encore_lib::metapb::Bucket as MetaBucket;
        let buckets = buckets
            .iter()
            .map(|(name, public)| {
                (
                    name.to_string(),
                    MetaBucket {
                        name: name.to_string(),
                        public: *public,
                        ..Default::default()
                    },
                )
            })
            .collect();
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    buckets,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn builds_bucket_cluster_for_declared_buckets() {
        let meta = meta_with_buckets(&[("images", true), ("private", false)]);
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .objects("http://127.0.0.1:9999", "http://127.0.0.1:9999")
            .for_service("svc");

        let resources = cfg.infra.expect("infra").resources.expect("resources");
        assert_eq!(resources.bucket_clusters.len(), 1);
        let cluster = &resources.bucket_clusters[0];

        // GCS provider pointed anonymously at the emulator endpoint, with local
        // signing enabled (a dummy access id + a real, parseable RSA PEM key).
        match cluster.provider.as_ref().expect("provider") {
            bucket_cluster::Provider::Gcs(gcs) => {
                assert_eq!(gcs.endpoint.as_deref(), Some("http://127.0.0.1:9999"));
                assert!(gcs.anonymous);
                let ls = gcs.local_sign.as_ref().expect("local_sign");
                assert_eq!(ls.base_url, "http://127.0.0.1:9999");
                assert_eq!(ls.access_id, "dummy-sa@encore.local");
                assert!(ls.private_key.starts_with("-----BEGIN PRIVATE KEY-----"));
                assert!(
                    ls.private_key
                        .trim_end()
                        .ends_with("-----END PRIVATE KEY-----")
                );
            }
            _ => panic!("expected a GCS provider"),
        }

        // One entry per bucket, sorted; the public bucket carries a public URL.
        let names: Vec<&str> = cluster
            .buckets
            .iter()
            .map(|b| b.encore_name.as_str())
            .collect();
        assert_eq!(names, ["images", "private"]);
        let images = cluster
            .buckets
            .iter()
            .find(|b| b.encore_name == "images")
            .unwrap();
        assert_eq!(
            images.public_base_url.as_deref(),
            Some("http://127.0.0.1:9999/images")
        );
        let private = cluster
            .buckets
            .iter()
            .find(|b| b.encore_name == "private")
            .unwrap();
        assert!(private.public_base_url.is_none());
        assert_eq!(private.versioned, Some(false));
        assert_eq!(
            private.default_storage_class,
            encore_lib::runtimepb::bucket::StorageClass::Unspecified as i32
        );
    }

    #[test]
    fn a_local_bucket_says_its_versioning_and_class() {
        use encore_lib::metapb::bucket::StorageClass as Declared;
        use encore_lib::runtimepb::bucket::StorageClass as Runtime;
        for (declared, runtime) in [
            (Declared::Standard, Runtime::Unspecified),
            (Declared::Infrequent, Runtime::Infrequent),
            (Declared::Cold, Runtime::Cold),
            (Declared::Auto, Runtime::Auto),
        ] {
            let bucket = encore_lib::metapb::Bucket {
                name: "files".into(),
                versioned: true,
                storage_class: declared as i32,
                ..Default::default()
            };
            let delta = bucket_delta(&bucket, "http://e", "http://e", None, "test:x");
            let resources = delta.infra.unwrap().resources.unwrap();
            let rt = &resources.bucket_clusters[0].buckets[0];
            assert_eq!(rt.versioned, Some(true));
            assert_eq!(rt.default_storage_class, runtime as i32, "{declared:?}");
        }
    }

    #[test]
    fn a_prefixed_local_bucket_has_the_prefix_in_its_public_base_url() {
        let bucket = encore_lib::metapb::Bucket {
            name: "files".into(),
            public: true,
            ..Default::default()
        };
        let base = |prefix: Option<&str>| {
            let delta = bucket_delta(
                &bucket,
                "http://e",
                "http://e/",
                prefix.map(str::to_string),
                "test:x",
            );
            let resources = delta.infra.unwrap().resources.unwrap();
            resources.bucket_clusters[0].buckets[0]
                .public_base_url
                .clone()
                .unwrap()
        };
        // The runtime appends only the key, so the URL reaches the object
        // stored under the prefix.
        assert_eq!(base(Some("inst/")), "http://e/files/inst");
        assert_eq!(base(None), "http://e/files");
    }

    #[test]
    fn no_bucket_cluster_without_objects_endpoint() {
        let meta = meta_with_buckets(&[("images", false)]);
        // Buckets are declared but no emulator endpoint is set, so nothing is emitted.
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .for_service("svc");
        let resources = cfg.infra.unwrap().resources.unwrap();
        assert!(resources.bucket_clusters.is_empty());
    }

    /// Metadata declaring topics `orders` (exactly-once, ordered by `user_id`)
    /// and `events`, with one subscription `processor` on `orders`.
    fn meta_with_pubsub() -> AppProto {
        use encore_lib::metapb::{PubSubSubscription as MetaSub, PubSubTopic as MetaTopic};
        let pubsub_topics = [
            (
                "orders".to_string(),
                MetaTopic {
                    name: "orders".to_string(),
                    delivery_guarantee: 1, // EXACTLY_ONCE
                    ordered: true,
                    ..Default::default()
                },
            ),
            (
                "events".to_string(),
                MetaTopic {
                    name: "events".to_string(),
                    ..Default::default()
                },
            ),
        ]
        .into();
        let pubsub_subscriptions = [(
            "orders.processor".to_string(),
            MetaSub {
                topic: "orders".to_string(),
                name: "processor".to_string(),
                ..Default::default()
            },
        )]
        .into();
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    pubsub_topics,
                    pubsub_subscriptions,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn builds_pubsub_cluster_for_declared_topics() {
        let meta = meta_with_pubsub();
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .pubsub("127.0.0.1:4150")
            .for_service("svc");

        let resources = cfg.infra.expect("infra").resources.expect("resources");
        assert_eq!(resources.pubsub_clusters.len(), 1);
        let cluster = &resources.pubsub_clusters[0];

        // NSQ provider pointed at the local server.
        match cluster.provider.as_ref().expect("provider") {
            pub_sub_cluster::Provider::Nsq(nsq) => {
                assert_eq!(nsq.hosts, vec!["127.0.0.1:4150".to_string()]);
            }
            _ => panic!("expected an NSQ provider"),
        }

        // Topics sorted by name; cloud_name == encore_name for valid names; the
        // ordered, exactly-once topic carries those through.
        let names: Vec<&str> = cluster
            .topics
            .iter()
            .map(|t| t.encore_name.as_str())
            .collect();
        assert_eq!(names, ["events", "orders"]);
        let orders = cluster
            .topics
            .iter()
            .find(|t| t.encore_name == "orders")
            .unwrap();
        assert_eq!(orders.cloud_name, "orders");
        assert_eq!(
            orders.delivery_guarantee,
            pub_sub_topic::DeliveryGuarantee::ExactlyOnce as i32
        );
        assert!(orders.ordered);

        // One subscription mapping to its topic; cloud names mirror encore names.
        assert_eq!(cluster.subscriptions.len(), 1);
        let sub = &cluster.subscriptions[0];
        assert_eq!(sub.topic_encore_name, "orders");
        assert_eq!(sub.subscription_encore_name, "processor");
        assert_eq!(sub.topic_cloud_name, "orders");
        assert_eq!(sub.subscription_cloud_name, "processor");
        assert!(!sub.push_only);
    }

    /// The hosts and topics of each Pub/Sub cluster, in order.
    fn pubsub_clusters(cfg: RuntimeConfig) -> Vec<(Vec<String>, Vec<String>, Vec<String>)> {
        let resources = cfg.infra.unwrap().resources.unwrap();
        resources
            .pubsub_clusters
            .into_iter()
            .map(|cluster| {
                let Some(pub_sub_cluster::Provider::Nsq(nsq)) = cluster.provider else {
                    panic!("expected an NSQ provider");
                };
                let topics = cluster
                    .topics
                    .iter()
                    .map(|t| format!("{}={}", t.encore_name, t.cloud_name))
                    .collect();
                let subs = cluster
                    .subscriptions
                    .iter()
                    .map(|s| format!("{}/{}", s.topic_cloud_name, s.subscription_cloud_name))
                    .collect();
                (nsq.hosts, topics, subs)
            })
            .collect()
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    /// A remapped topic and its subscriptions are on a cluster of their own,
    /// under the topic's name there; the rest stay on the local server.
    #[test]
    fn a_remapped_topic_is_on_its_nsq() {
        use encore_lib::settings::PubSubBinding;
        let meta = meta_with_pubsub();
        let mut bindings = ResourceBindings::default();
        bindings.pubsub.insert(
            "orders".to_string(),
            PubSubBinding::Nsq {
                hosts: strings(&["nsq-a:4150", "nsq-b:4150"]),
                topic: Some("orders_v2".to_string()),
            },
        );
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .resource_bindings(Arc::new(bindings))
            .pubsub("127.0.0.1:4150")
            .for_service("svc");
        assert_eq!(
            pubsub_clusters(cfg),
            vec![
                (
                    strings(&["127.0.0.1:4150"]),
                    strings(&["events=events"]),
                    vec![]
                ),
                (
                    strings(&["nsq-a:4150", "nsq-b:4150"]),
                    strings(&["orders=orders_v2"]),
                    strings(&["orders_v2/processor"])
                ),
            ]
        );
    }

    /// A remapped topic whose name there NSQ doesn't take is left out, rather
    /// than handed to the SDK, which can't use it.
    #[test]
    fn a_remapped_topic_nsq_cant_name_is_left_out() {
        use encore_lib::settings::{NsqBroker, PubSubBinding};
        let meta = meta_with_pubsub();
        let mut bindings = ResourceBindings {
            pubsub_broker: Some(NsqBroker {
                name: "team".to_string(),
                hosts: strings(&["nsq:4150"]),
                topic_prefix: Some("p".repeat(59)),
            }),
            ..Default::default()
        };
        bindings.pubsub.insert(
            "events".to_string(),
            PubSubBinding::Nsq {
                hosts: strings(&["own:4150"]),
                topic: None,
            },
        );
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .resource_bindings(Arc::new(bindings))
            .for_service("svc");
        // "orders", and its subscription, would be 65 bytes there.
        assert_eq!(
            pubsub_clusters(cfg),
            vec![(strings(&["own:4150"]), strings(&["events=events"]), vec![])]
        );
    }

    /// With a default broker, every topic is on it, and no local server is
    /// needed; a topic's own remap still wins.
    #[test]
    fn the_default_broker_takes_every_topic_not_remapped() {
        use encore_lib::settings::{NsqBroker, PubSubBinding};
        let meta = meta_with_pubsub();
        let mut bindings = ResourceBindings {
            pubsub_broker: Some(NsqBroker {
                name: "team".to_string(),
                hosts: strings(&["http://lookupd:4161"]),
                topic_prefix: Some("app.".to_string()),
            }),
            ..Default::default()
        };
        bindings.pubsub.insert(
            "events".to_string(),
            PubSubBinding::Nsq {
                hosts: strings(&["own:4150"]),
                topic: None,
            },
        );
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .resource_bindings(Arc::new(bindings))
            .for_service("svc");
        assert_eq!(
            pubsub_clusters(cfg),
            vec![
                (
                    strings(&["http://lookupd:4161"]),
                    strings(&["orders=app.orders"]),
                    strings(&["app.orders/processor"])
                ),
                (strings(&["own:4150"]), strings(&["events=events"]), vec![]),
            ]
        );
    }

    /// Every process gets every field the app declares, in a run's and a
    /// test's config alike, so a field it only binds by name travels as
    /// declared.
    #[test]
    fn the_deployment_carries_the_declared_reqctx_fields() {
        use encore_lib::metapb::ContextField;
        let field = |name: &str, pubsub, trace| ContextField {
            name: name.to_string(),
            pubsub,
            trace,
            ..Default::default()
        };
        let context_fields = [
            ("user".to_string(), field("user", true, true)),
            ("tenant".to_string(), field("tenant", false, true)),
        ]
        .into();
        let meta = AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    context_fields,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let generator = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d");
        let want = [
            encore_lib::runtimepb::ReqctxField {
                name: "tenant".to_string(),
                pubsub: false,
                trace: true,
            },
            encore_lib::runtimepb::ReqctxField {
                name: "user".to_string(),
                pubsub: true,
                trace: true,
            },
        ];
        for cfg in [generator.for_service("svc"), generator.for_tests()] {
            assert_eq!(cfg.deployment.expect("deployment").reqctx_fields, want);
        }

        // Under test, Encore's own too: the id of the test a request is
        // made for, which travels on calls and messages and is on spans. A
        // test session's services and a test's process are told alike.
        let generator = RuntimeConfigGenerator::new(&meta, EnvDesc::test("app", "app"), "d");
        for cfg in [generator.for_service("svc"), generator.for_tests()] {
            let fields = cfg.deployment.expect("deployment").reqctx_fields;
            let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
            assert_eq!(names, ["encore-test", "tenant", "user"]);
            assert!(fields[0].pubsub && fields[0].trace);
        }
    }

    #[test]
    fn the_deployment_carries_the_declared_metrics() {
        use encore_lib::metapb::{Metric, metric};
        let metrics = [(
            "latency".to_string(),
            Metric {
                name: "latency".to_string(),
                description: Some("How long it took.".to_string()),
                unit: Some("s".to_string()),
                kind: Some(metric::Kind::Histogram(metric::Histogram {
                    buckets: vec![0.1, 1.0],
                })),
                ..Default::default()
            },
        )]
        .into();
        let meta = AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    metrics,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .for_service("svc");
        let metrics = cfg.deployment.expect("deployment").metrics;
        assert_eq!(
            metrics,
            [encore_lib::runtimepb::Metric {
                encore_name: "latency".to_string(),
                services: Vec::new(),
                unit: "s".to_string(),
                description: "How long it took.".to_string(),
                buckets: vec![0.1, 1.0],
            }]
        );
    }

    #[test]
    fn no_pubsub_cluster_without_host() {
        let meta = meta_with_pubsub();
        // Topics are declared but no NSQ host is set, so nothing is emitted.
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .for_service("svc");
        let resources = cfg.infra.unwrap().resources.unwrap();
        assert!(resources.pubsub_clusters.is_empty());
    }

    /// Metadata declaring `names` as caches: Redis databases that are not
    /// persistent, as the metadata describes an SDK's cache cluster.
    fn meta_with_caches(names: &[&str]) -> AppProto {
        use encore_lib::metapb::RedisDatabase as MetaRedis;
        let redis_databases = names
            .iter()
            .map(|name| {
                (
                    name.to_string(),
                    MetaRedis {
                        name: name.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    redis_databases,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Each of `names` mounted, as the server would: in the order given.
    fn mounted(names: &[&str]) -> BTreeMap<String, i32> {
        names
            .iter()
            .enumerate()
            .map(|(i, name)| (name.to_string(), i as i32))
            .collect()
    }

    #[test]
    fn builds_one_redis_cluster_for_every_cache() {
        let meta = meta_with_caches(&["sessions", "profiles"]);
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .cache("127.0.0.1:6379", mounted(&["sessions", "profiles"]))
            .for_service("svc");

        let infra = cfg.infra.expect("infra");
        let resources = infra.resources.expect("resources");
        assert_eq!(resources.redis_clusters.len(), 1);
        let cluster = &resources.redis_clusters[0];

        // One primary server, the run's local Redis. Not `in_memory`: the daemon
        // runs the server, so the runtime must not start one of its own.
        assert_eq!(cluster.servers.len(), 1);
        assert_eq!(cluster.servers[0].host, "127.0.0.1:6379");
        assert_eq!(cluster.servers[0].kind, ServerKind::Primary as i32);
        assert!(!cluster.in_memory);

        // One database per declared Redis database, sorted by name, each as
        // the logical database the server mounted it as — not its place among
        // the names — and with its own key prefix.
        let names: Vec<&str> = cluster
            .databases
            .iter()
            .map(|d| d.encore_name.as_str())
            .collect();
        assert_eq!(names, ["profiles", "sessions"]);
        assert_eq!(cluster.databases[0].database_idx, 1);
        assert_eq!(cluster.databases[1].database_idx, 0);
        assert_eq!(
            cluster.databases[0].key_prefix.as_deref(),
            Some("profiles/")
        );
        assert_eq!(
            cluster.databases[1].key_prefix.as_deref(),
            Some("sessions/")
        );

        // Every database carries a read-write pool, and the role it references
        // exists in the credentials. The runtime connects through pools only —
        // a database without one is skipped, and every operation on it then
        // fails, as on a database that was never set up.
        let credentials = infra.credentials.expect("credentials");
        assert_eq!(credentials.redis_roles.len(), 1);
        let role = &credentials.redis_roles[0];
        assert!(role.auth.is_none(), "the local server takes no auth");
        for db in &cluster.databases {
            assert_eq!(db.conn_pools.len(), 1, "{}", db.encore_name);
            let pool = &db.conn_pools[0];
            assert!(!pool.is_readonly);
            assert_eq!(pool.role_rid, role.rid);
        }
    }

    /// A Redis database that is storage gets a logical database on the run's
    /// server like one that is a cache, in one list with them: one server
    /// holds both, and only storage is kept from eviction.
    #[test]
    fn storage_and_caches_share_the_server() {
        use encore_lib::metapb::{RedisDatabase as MetaRedis, RedisDatabaseDef};

        let mut meta = meta_with_caches(&["profiles"]);
        let resources = meta.data.resources.as_mut().expect("resources");
        for (name, persistent) in [("sessions", false), ("ledger", true)] {
            resources.redis_databases.insert(
                name.to_string(),
                MetaRedis {
                    name: name.to_string(),
                    def: Some(RedisDatabaseDef {
                        persistent,
                        ..Default::default()
                    }),
                },
            );
        }
        assert_eq!(redis_names(resources), ["ledger", "profiles", "sessions"]);
        // Only what is declared to be storage is kept from eviction.
        assert_eq!(
            redis_databases(resources),
            [
                ("ledger".to_string(), true),
                ("profiles".to_string(), false),
                ("sessions".to_string(), false),
            ]
        );

        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .cache(
                "127.0.0.1:6379",
                mounted(&["ledger", "profiles", "sessions"]),
            )
            .for_service("svc");
        let resources = cfg.infra.expect("infra").resources.expect("resources");
        let databases: Vec<(&str, i32, Option<&str>)> = resources.redis_clusters[0]
            .databases
            .iter()
            .map(|d| {
                (
                    d.encore_name.as_str(),
                    d.database_idx,
                    d.key_prefix.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            databases,
            [
                ("ledger", 0, Some("ledger/")),
                ("profiles", 1, Some("profiles/")),
                ("sessions", 2, Some("sessions/")),
            ]
        );
    }

    #[test]
    fn redis_databases_past_the_sixteenth_have_an_index_of_their_own() {
        // Redis has 16 logical databases unless configured otherwise; the
        // local server has as many as are asked for.
        let names: Vec<String> = (0..18).map(|i| format!("c{i:02}")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let meta = meta_with_caches(&refs);
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .cache("127.0.0.1:6379", mounted(&refs))
            .for_service("svc");

        let cluster = &cfg.infra.unwrap().resources.unwrap().redis_clusters[0];
        assert_eq!(cluster.databases.len(), 18);
        assert_eq!(cluster.databases[16].database_idx, 16);
        assert_eq!(cluster.databases[16].encore_name, "c16");
        assert_eq!(cluster.databases[16].key_prefix.as_deref(), Some("c16/"));
    }

    /// The per-instance cache delta must be self-contained: one cluster with
    /// the caller's database index and key prefix, and the read-write pool's
    /// role present in the credentials (the runtime connects through pools
    /// only, and a pool referencing a missing role fails the whole cluster).
    #[test]
    fn cache_cluster_delta_carries_database_and_role() {
        let delta = cache_cluster_delta(
            "sessions",
            "127.0.0.1:6379",
            RedisPlace::Shared {
                database_idx: 3,
                key_prefix: "sessions/".to_string(),
            },
            "exec",
        );

        let infra = delta.infra.expect("infra");
        let resources = infra.resources.expect("resources");
        assert_eq!(resources.redis_clusters.len(), 1);
        let cluster = &resources.redis_clusters[0];
        assert!(!cluster.in_memory);
        assert_eq!(cluster.servers.len(), 1);
        assert_eq!(cluster.servers[0].host, "127.0.0.1:6379");
        assert_eq!(cluster.servers[0].kind, ServerKind::Primary as i32);

        assert_eq!(cluster.databases.len(), 1);
        let db = &cluster.databases[0];
        assert_eq!(db.encore_name, "sessions");
        assert_eq!(db.database_idx, 3);
        assert_eq!(db.key_prefix.as_deref(), Some("sessions/"));
        assert_eq!(db.conn_pools.len(), 1);
        assert!(!db.conn_pools[0].is_readonly);

        let credentials = infra.credentials.expect("credentials");
        assert_eq!(credentials.redis_roles.len(), 1);
        let role = &credentials.redis_roles[0];
        assert_eq!(db.conn_pools[0].role_rid, role.rid);
        assert!(role.auth.is_none(), "the local server takes no auth");
    }

    /// A namespace is the cluster's alone, so its keys need no index or prefix
    /// to themselves; the role's user is what gets a connection there.
    #[test]
    fn cache_cluster_delta_reaches_a_namespace_as_its_user() {
        let delta = cache_cluster_delta(
            "sessions",
            "127.0.0.1:6379",
            RedisPlace::Namespace("inst1.sessions"),
            "test:inst1",
        );

        let infra = delta.infra.expect("infra");
        let db = &infra.resources.expect("resources").redis_clusters[0].databases[0];
        assert_eq!(db.database_idx, 0);
        assert_eq!(db.key_prefix, None);

        let role = &infra.credentials.expect("credentials").redis_roles[0];
        assert_eq!(db.conn_pools[0].role_rid, role.rid);
        let Some(redis_role::Auth::Acl(acl)) = &role.auth else {
            panic!("the role authenticates as a user: {:?}", role.auth);
        };
        assert_eq!(acl.username, "inst1.sessions");
        assert!(
            acl.password.is_some(),
            "a client with no password does not authenticate"
        );
    }

    /// The test-mode base config carries the developer's user secrets,
    /// exactly as a run's config does — nothing else supplies them in tests.
    #[test]
    fn for_tests_embeds_user_secrets() {
        let meta = meta_with_secrets(
            &["svc"],
            &[("APIKey", "global"), ("Token", "service:svc")],
            &[],
        );
        let mut secrets = encore_lib::secrets_user::UserSecrets::default();
        secrets
            .shared
            .insert("APIKey".to_string(), "hunter2".to_string());
        secrets.services.insert(
            "svc".to_string(),
            [("Token".to_string(), "t".to_string())].into(),
        );

        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::test("app", "app"), "d")
            .secrets(secrets)
            .for_tests();

        let app_secrets = cfg
            .infra
            .expect("infra")
            .resources
            .expect("resources")
            .app_secrets;
        let shared = app_secrets
            .iter()
            .find(|s| s.encore_name == "APIKey" && s.services == ["*"])
            .expect("global secret");
        match shared.data.as_ref().and_then(|d| d.source.as_ref()) {
            Some(secret_data::Source::Embedded(v)) => assert_eq!(v, b"hunter2"),
            other => panic!("expected embedded value, got {other:?}"),
        }
        assert!(
            app_secrets
                .iter()
                .any(|s| s.encore_name == "Token" && s.services == ["svc"]),
            "service-scoped secret missing"
        );
    }

    /// A shared secret or config only a system test suite's code reads is
    /// given to no service. The suite's process hosts every service, and is
    /// given it as one given to them all.
    #[test]
    fn a_suite_s_process_has_the_shared_values_only_its_code_reads() {
        let meta = meta_with_secrets(
            &["svc", "other"],
            &[
                ("OnlySuite", "shared"),
                ("ByService", "shared"),
                ("Unread", "shared"),
                ("Own", "service:svc"),
            ],
            &[("svc", "ByService")],
        );
        let mut secrets = encore_lib::secrets_user::UserSecrets::default();
        for name in ["OnlySuite", "ByService", "Unread", "Own"] {
            secrets.shared.insert(name.to_string(), "v".to_string());
        }
        let config = |name: &str, services: &[&str]| AppConfig {
            rid: format!("config:{name}"),
            encore_name: name.to_string(),
            json_schema: "{}".into(),
            value: b"{}".to_vec(),
            services: services.iter().map(|s| s.to_string()).collect(),
        };
        let generator = || {
            RuntimeConfigGenerator::new(&meta, EnvDesc::test("app", "app"), "d")
                .secrets(secrets.clone())
                .configs(vec![
                    config("only-suite", &[]),
                    config("by-service", &["svc"]),
                    config("unread", &[]),
                ])
        };
        let given = |cfg: RuntimeConfig| {
            let resources = cfg.infra.unwrap().resources.unwrap();
            let pairs = |pairs: Vec<(String, Vec<String>)>| -> BTreeMap<String, Vec<String>> {
                pairs.into_iter().collect()
            };
            (
                pairs(
                    resources
                        .app_secrets
                        .into_iter()
                        .map(|s| (s.encore_name, s.services))
                        .collect(),
                ),
                pairs(
                    resources
                        .app_configs
                        .into_iter()
                        .map(|c| (c.encore_name, c.services))
                        .collect(),
                ),
            )
        };
        let names =
            |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };

        // A suite's process: what its code reads, and no more. `Own` has a
        // value in the shared table only, which is not svc's own.
        let (secrets_given, configs_given) = given(
            generator()
                .read_by_suite(names(&["OnlySuite", "Own"]), names(&["only-suite"]))
                .for_tests(),
        );
        assert_eq!(
            secrets_given,
            BTreeMap::from([
                ("ByService".to_string(), names(&["svc"])),
                ("OnlySuite".to_string(), names(&["*"])),
            ])
        );
        assert_eq!(
            configs_given,
            BTreeMap::from([
                ("by-service".to_string(), names(&["svc"])),
                ("only-suite".to_string(), names(&["*"])),
                ("unread".to_string(), names(&[])),
            ])
        );

        // Any other process: as before.
        let (secrets_given, configs_given) = given(generator().for_tests());
        assert_eq!(
            secrets_given,
            BTreeMap::from([("ByService".to_string(), names(&["svc"]))])
        );
        assert_eq!(configs_given["only-suite"], names(&[]));
    }

    #[test]
    fn no_redis_cluster_without_host() {
        let meta = meta_with_caches(&["sessions"]);
        // Caches are declared but no Redis host is set, so nothing is emitted —
        // the runtime falls back to its no-op client rather than a wrong address.
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .for_service("svc");
        let resources = cfg.infra.unwrap().resources.unwrap();
        assert!(resources.redis_clusters.is_empty());
    }

    #[test]
    fn no_redis_cluster_without_caches() {
        let meta = AppProto::default();
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .cache("127.0.0.1:6379", BTreeMap::new())
            .for_service("svc");
        let resources = cfg.infra.unwrap().resources.unwrap();
        assert!(resources.redis_clusters.is_empty());
    }

    /// A database the server has not mounted has no number to give: it is
    /// left out, rather than pointed at a logical database that is another's.
    #[test]
    fn a_database_not_mounted_is_left_out() {
        let meta = meta_with_caches(&["sessions", "profiles"]);
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .cache("127.0.0.1:6379", mounted(&["sessions"]))
            .for_service("svc");
        let cluster = &cfg.infra.unwrap().resources.unwrap().redis_clusters[0];
        let names: Vec<&str> = cluster
            .databases
            .iter()
            .map(|d| d.encore_name.as_str())
            .collect();
        assert_eq!(names, ["sessions"]);
    }

    #[test]
    fn remaps_bucket_to_external_provider_alongside_local() {
        let meta = meta_with_buckets(&[("images", true), ("logs", false)]);
        let mut bindings = ResourceBindings::default();
        bindings.objects.insert(
            "images".to_string(),
            BucketBinding::S3 {
                cloud_name: "my-images".to_string(),
                region: "us-west-2".to_string(),
                endpoint: None,
                key_prefix: None,
                public_base_url: None,
                access_key_id: None,
                secret_access_key: None,
                force_path_style: false,
            },
        );
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .resource_bindings(Arc::new(bindings))
            .objects("http://127.0.0.1:9999", "http://127.0.0.1:9999")
            .for_service("svc");

        let resources = cfg.infra.unwrap().resources.unwrap();
        // One S3 cluster (remapped "images") plus one local emulator cluster
        // (for "logs").
        assert_eq!(resources.bucket_clusters.len(), 2);

        let images = resources
            .bucket_clusters
            .iter()
            .find(|c| c.rid == "bucket-cluster:images")
            .expect("remapped cluster");
        match images.provider.as_ref().unwrap() {
            bucket_cluster::Provider::S3(s3) => assert_eq!(s3.region, "us-west-2"),
            _ => panic!("expected an S3 provider"),
        }
        assert_eq!(images.buckets[0].encore_name, "images");
        assert_eq!(images.buckets[0].cloud_name, "my-images");

        let local = resources
            .bucket_clusters
            .iter()
            .find(|c| c.rid == "bucket-cluster:local")
            .expect("local cluster");
        let names: Vec<&str> = local
            .buckets
            .iter()
            .map(|b| b.encore_name.as_str())
            .collect();
        assert_eq!(names, ["logs"]);
    }

    #[test]
    fn a_local_secret_must_match_its_name_and_owner() {
        let mut meta = meta_with_secrets(
            &["users", "billing"],
            &[("Key", "service:users"), ("Other", "service:billing")],
            &[],
        );
        let secrets = &mut meta.data.resources.as_mut().unwrap().secrets;
        let users = secrets.remove("users.Key").unwrap();
        let other = secrets.remove("billing.Other").unwrap();
        secrets.insert("billing.Key".into(), users);
        secrets.insert("billing.Token".into(), other);

        let mut values = UserSecrets::default();
        values.services.insert(
            "billing".into(),
            [("Key".into(), "x".into()), ("Token".into(), "y".into())].into(),
        );
        let generator =
            RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d").secrets(values);
        assert!(generator.app_secrets().is_empty());
    }

    /// Each value is given to the services that should have it: a service's
    /// own `APIKey` to that service alone, so two services each have their
    /// own; a shared secret to the services that read it; a global one to
    /// every service. A shared value nobody reads, or nobody declares, is
    /// given to no one.
    #[test]
    fn secrets_are_given_to_the_services_that_should_have_them() {
        let meta = meta_with_secrets(
            &["users", "billing", "orders"],
            &[
                ("Signing", "shared"),
                ("Unread", "shared"),
                ("Telemetry", "global"),
                ("APIKey", "service:users"),
                ("APIKey", "service:billing"),
            ],
            &[("users", "Signing"), ("billing", "Signing")],
        );
        let mut secrets = UserSecrets::default();
        for name in ["Signing", "Unread", "Telemetry", "Undeclared"] {
            secrets.shared.insert(name.to_string(), name.to_lowercase());
        }
        for svc in ["users", "billing"] {
            secrets.services.insert(
                svc.to_string(),
                [("APIKey".to_string(), format!("{svc}-value"))].into(),
            );
        }

        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .secrets(secrets)
            .for_service("users");

        let resources = cfg.infra.unwrap().resources.unwrap();
        let mut found: Vec<(&str, &str, Vec<&str>)> = resources
            .app_secrets
            .iter()
            .map(|s| {
                let value = match s.data.as_ref().unwrap().source.as_ref().unwrap() {
                    secret_data::Source::Embedded(bytes) => std::str::from_utf8(bytes).unwrap(),
                    other => panic!("expected an embedded value, got {other:?}"),
                };
                let services = s.services.iter().map(String::as_str).collect();
                (s.encore_name.as_str(), value, services)
            })
            .collect();
        found.sort();

        assert_eq!(
            found,
            [
                ("APIKey", "billing-value", vec!["billing"]),
                ("APIKey", "users-value", vec!["users"]),
                ("Signing", "signing", vec!["billing", "users"]),
                ("Telemetry", "telemetry", vec!["*"]),
            ]
        );
    }

    /// A value is taken from the table the declaration's scope says. When a
    /// secret changes scope, the value left in the other table is ignored, so
    /// the service is given the one value the declaration reads rather than
    /// two of one name.
    #[test]
    fn a_value_left_in_the_other_table_is_ignored() {
        // `APIKey` was `users`' own and is now shared; `Token` the other way.
        let meta = meta_with_secrets(
            &["users"],
            &[("APIKey", "shared"), ("Token", "service:users")],
            &[("users", "APIKey")],
        );
        let mut secrets = UserSecrets::default();
        for name in ["APIKey", "Token"] {
            secrets
                .shared
                .insert(name.to_string(), "shared".to_string());
        }
        secrets.services.insert(
            "users".to_string(),
            [
                ("APIKey".to_string(), "own".to_string()),
                ("Token".to_string(), "own".to_string()),
            ]
            .into(),
        );

        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .secrets(secrets)
            .for_service("users");

        let resources = cfg.infra.unwrap().resources.unwrap();
        let mut found: Vec<(&str, &str)> = resources
            .app_secrets
            .iter()
            .map(|s| (s.encore_name.as_str(), s.rid.as_str()))
            .collect();
        found.sort();
        assert_eq!(
            found,
            [("APIKey", "secret:APIKey"), ("Token", "secret:users.Token")]
        );
    }

    /// A Python service that reads a shared secret through
    /// `Secret[str].named` is given its value, as the declaring service is:
    /// the parser records the read as the binding service's.
    #[test]
    fn a_named_shared_secret_reaches_the_binding_service() {
        use encore_parser::{FileInput, parse_app_with_usage};
        let parsed = parse_app_with_usage(vec![
            FileInput::encore_service(
                "/app/users/encore.service.json",
                r#"{"name":"users","lang":"python"}"#,
            ),
            FileInput::python(
                "/app/users/secrets.py",
                "from encore.secrets import Secret\nSUPPORT = Secret[str](\"SupportEmail\", scope=\"shared\")\n",
            ),
            FileInput::encore_service(
                "/app/mailer/encore.service.json",
                r#"{"name":"mailer","lang":"python"}"#,
            ),
            FileInput::python(
                "/app/mailer/main.py",
                "from encore.secrets import Secret\nSUPPORT = Secret[str].named(\"SupportEmail\")\ndef read():\n    return SUPPORT.value\n",
            ),
        ]);
        assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
        let meta = parsed.to_proto();
        let mut secrets = UserSecrets::default();
        secrets
            .shared
            .insert("SupportEmail".to_string(), "help@example.com".to_string());

        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .secrets(secrets)
            .for_service("mailer");

        let resources = cfg.infra.unwrap().resources.unwrap();
        let found: Vec<(&str, Vec<&str>)> = resources
            .app_secrets
            .iter()
            .map(|s| {
                let services = s.services.iter().map(String::as_str).collect();
                (s.encore_name.as_str(), services)
            })
            .collect();
        // The declaring service never reads it, so it is not given it.
        assert_eq!(found, [("SupportEmail", vec!["mailer"])]);
    }

    /// An app whose services have their root directories under `root`,
    /// each written relative to it or not.
    fn meta_with_roots(root: &Path, services: &[(&str, &str)], relative: bool) -> AppProto {
        use encore_lib::source_index::IndexBuilder;
        let mut meta = meta_with(&services.iter().map(|(n, _)| *n).collect::<Vec<_>>(), &[]);
        let mut index = IndexBuilder::new();
        let resources = meta.data.resources.as_mut().unwrap();
        for (name, dir) in services {
            let path = match relative {
                true => Path::new(dir).to_path_buf(),
                false => root.join(dir),
            };
            resources.services.get_mut(*name).unwrap().def = Some(encore_lib::metapb::ServiceDef {
                root_dir: index.intern(path),
                ..Default::default()
            });
        }
        meta.repo.source_index = Some(index.finish());
        meta
    }

    /// A process's directory names the service whose root holds it — the
    /// innermost one where roots nest — and none outside every service.
    #[test]
    fn a_directory_names_the_service_whose_root_holds_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for sub in ["users/pkg/store", "billing", "billing/invoices", "scripts"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        let services = [
            ("users", "users"),
            ("billing", "billing"),
            ("invoices", "billing/invoices"),
        ];
        for relative in [false, true] {
            let meta = meta_with_roots(root, &services, relative);
            let at = |dir: &str| service_at(&meta, root, &root.join(dir));
            assert_eq!(at("users").as_deref(), Some("users"));
            assert_eq!(at("users/pkg/store").as_deref(), Some("users"));
            assert_eq!(at("billing").as_deref(), Some("billing"));
            assert_eq!(at("billing/invoices").as_deref(), Some("invoices"));
            assert_eq!(at("scripts"), None);
            assert_eq!(service_at(&meta, root, root), None);
            // A relative directory is the app root's.
            assert_eq!(
                service_at(&meta, root, Path::new("users")).as_deref(),
                Some("users")
            );
        }
    }

    /// A config hosting every service lists the first service ahead of the
    /// rest, which keep their order by name.
    #[test]
    fn the_first_service_is_hosted_first() {
        let meta = meta_with(&["billing", "orders", "users"], &[]);
        let hosted = |first: Option<&str>| -> Vec<String> {
            RuntimeConfigGenerator::new(&meta, EnvDesc::test("app", "app"), "d")
                .first_service(first.map(str::to_string))
                .for_tests()
                .deployment
                .unwrap()
                .hosted_services
                .into_iter()
                .map(|s| s.name)
                .collect()
        };
        assert_eq!(hosted(None), ["billing", "orders", "users"]);
        assert_eq!(hosted(Some("users")), ["users", "billing", "orders"]);
    }

    /// A test process testing one service hosts it alone, so it is given only
    /// that service's own configs, never another's of the same name; one
    /// testing none hosts every service. Every gateway is hosted either way.
    #[test]
    fn a_tested_service_is_hosted_alone() {
        let meta = meta_with(&["billing", "orders", "users"], &[]);
        let deployment = |tested: Option<&str>| {
            RuntimeConfigGenerator::new(&meta, EnvDesc::test("app", "app"), "d")
                .tested_service(tested.map(str::to_string))
                .for_tests()
                .deployment
                .unwrap()
        };
        let hosted = |tested: Option<&str>| -> Vec<String> {
            deployment(tested)
                .hosted_services
                .into_iter()
                .map(|s| s.name)
                .collect()
        };
        assert_eq!(hosted(None), ["billing", "orders", "users"]);
        assert_eq!(hosted(Some("orders")), ["orders"]);
        assert_eq!(
            deployment(Some("orders")).hosted_gateways,
            deployment(None).hosted_gateways
        );
    }

    #[test]
    fn an_app_without_local_secrets_declares_none() {
        let meta = meta_with(&["users"], &[]);
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .for_service("users");
        assert!(cfg.infra.unwrap().resources.unwrap().app_secrets.is_empty());
    }

    #[test]
    fn configs_and_their_live_file_reach_the_runtime_config() {
        let meta = meta_with(&["users"], &[]);
        let config = AppConfig {
            rid: "config:users.limits".into(),
            encore_name: "limits".into(),
            json_schema: "{}".into(),
            value: b"{\"max\":3}".to_vec(),
            services: vec!["users".into()],
        };
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .configs(vec![config.clone()])
            .config_source("/tmp/live.json")
            .for_service("users");
        let resources = cfg.infra.unwrap().resources.unwrap();
        assert_eq!(resources.app_configs, vec![config]);
        assert_eq!(
            resources.config_source,
            Some(ConfigSource {
                source: Some(config_source::Source::File("/tmp/live.json".into())),
            })
        );

        // Without either, there are none.
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::test("app", "app"), "d").for_tests();
        let resources = cfg.infra.unwrap().resources.unwrap();
        assert!(resources.app_configs.is_empty());
        assert_eq!(resources.config_source, None);
    }

    #[test]
    fn a_test_config_finds_every_service_at_the_test_calls_endpoint() {
        let meta = meta_with(&["billing", "users"], &[]);
        let base = "http://127.0.0.1:9400";
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::test("app", "app"), "d")
            .every_service_url(|service| {
                crate::daemon::test::calls::Target::Service.url(base, service)
            })
            .for_tests();
        let discovery = cfg.deployment.unwrap().service_discovery.unwrap();
        let mut urls: Vec<(String, String)> = discovery
            .services
            .into_iter()
            .map(|(name, location)| {
                assert_eq!(location.auth_methods, vec![noop_auth()], "{name}");
                (name, location.base_url)
            })
            .collect();
        urls.sort();
        assert_eq!(
            urls,
            vec![
                (
                    "billing".to_string(),
                    "http://127.0.0.1:9400/__encore/test-calls/billing".to_string()
                ),
                (
                    "users".to_string(),
                    "http://127.0.0.1:9400/__encore/test-calls/users".to_string()
                ),
            ]
        );
    }

    /// A test process is told of every gateway and frontend the app declares,
    /// at the endpoint's URL, so code under test can look one's URL up.
    #[test]
    fn a_test_config_gives_every_gateway_and_frontend_a_url() {
        use crate::daemon::test::calls::Target;
        use encore_lib::metapb::{Frontend as MetaFrontend, Gateway as MetaGateway};

        let mut meta = meta_with(&["billing"], &[]);
        let resources = meta.data.resources.as_mut().unwrap();
        for name in ["api", "admin"] {
            resources
                .gateways
                .insert(name.to_string(), MetaGateway::default());
        }
        resources
            .frontends
            .insert("web".to_string(), MetaFrontend::default());

        let base = "http://127.0.0.1:9400";
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::test("app", "app"), "d")
            .tested_service(Some("billing".to_string()))
            .every_gateway_url(|name| Target::Gateway.url(base, name))
            .every_frontend_url(|name| Target::Frontend.url(base, name))
            .for_tests();
        let resources = cfg.infra.unwrap().resources.unwrap();

        let mut gateways: Vec<(String, String, Vec<String>)> = resources
            .gateways
            .into_iter()
            .map(|gw| (gw.rid, gw.encore_name, gw.origins))
            .collect();
        gateways.sort();
        assert_eq!(
            gateways,
            [
                (
                    "gw:admin".to_string(),
                    "admin".to_string(),
                    vec!["http://127.0.0.1:9400/__encore/test-gateways/admin".to_string()]
                ),
                (
                    "gw:api".to_string(),
                    "api".to_string(),
                    vec!["http://127.0.0.1:9400/__encore/test-gateways/api".to_string()]
                ),
            ]
        );
        let frontends: Vec<(String, String, Vec<String>)> = resources
            .frontends
            .into_iter()
            .map(|fe| (fe.rid, fe.encore_name, fe.origins))
            .collect();
        assert_eq!(
            frontends,
            [(
                "fe:web".to_string(),
                "web".to_string(),
                vec!["http://127.0.0.1:9400/__encore/test-frontends/web".to_string()]
            )]
        );
    }

    #[test]
    fn fully_remapped_buckets_need_no_emulator_and_use_env_secret() {
        let meta = meta_with_buckets(&[("images", false)]);
        let mut bindings = ResourceBindings::default();
        bindings.objects.insert(
            "images".to_string(),
            BucketBinding::S3 {
                cloud_name: "my-images".to_string(),
                region: "auto".to_string(),
                endpoint: Some("https://minio.local:9000".to_string()),
                key_prefix: None,
                public_base_url: None,
                access_key_id: Some("AKIA".to_string()),
                secret_access_key: Some(SecretRef {
                    env: "S3_SECRET".to_string(),
                }),
                force_path_style: true,
            },
        );
        // No `.objects(...)`: the emulator is not running, but the remapped
        // bucket should still produce a cluster.
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .resource_bindings(Arc::new(bindings))
            .for_service("svc");

        let resources = cfg.infra.unwrap().resources.unwrap();
        assert_eq!(resources.bucket_clusters.len(), 1);
        match resources.bucket_clusters[0].provider.as_ref().unwrap() {
            bucket_cluster::Provider::S3(s3) => {
                assert_eq!(s3.endpoint.as_deref(), Some("https://minio.local:9000"));
                assert!(s3.force_path_style);
                assert_eq!(s3.access_key_id.as_deref(), Some("AKIA"));
                assert_eq!(s3.access_key_id_data, None);
                assert_eq!(
                    s3.secret_access_key.as_ref().unwrap().source,
                    Some(secret_data::Source::Env("S3_SECRET".to_string()))
                );
            }
            _ => panic!("expected an S3 provider"),
        }
    }

    /// An access key id given as `$NAME` or `${NAME}` is left to the process,
    /// which resolves it in its own environment, as it does the secret key:
    /// the daemon's environment may not have it, or have an older value.
    #[test]
    fn a_referenced_access_key_id_is_resolved_by_the_process() {
        for reference in ["$S3_KEY_ID", "${S3_KEY_ID}"] {
            let meta = meta_with_buckets(&[("images", false)]);
            let mut bindings = ResourceBindings::default();
            bindings.objects.insert(
                "images".to_string(),
                BucketBinding::S3 {
                    cloud_name: "my-images".to_string(),
                    region: "auto".to_string(),
                    endpoint: None,
                    key_prefix: None,
                    public_base_url: None,
                    access_key_id: Some(reference.to_string()),
                    secret_access_key: Some(SecretRef {
                        env: "S3_SECRET".to_string(),
                    }),
                    force_path_style: false,
                },
            );
            let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
                .resource_bindings(Arc::new(bindings))
                .for_service("svc");

            let resources = cfg.infra.unwrap().resources.unwrap();
            match resources.bucket_clusters[0].provider.as_ref().unwrap() {
                bucket_cluster::Provider::S3(s3) => {
                    assert_eq!(s3.access_key_id, None, "{reference}");
                    assert_eq!(
                        s3.access_key_id_data.as_ref().unwrap().source,
                        Some(secret_data::Source::Env("S3_KEY_ID".to_string())),
                        "{reference}"
                    );
                }
                _ => panic!("expected an S3 provider"),
            }
        }
    }

    #[test]
    fn a_remapped_bucket_keeps_its_declared_versioning_and_class() {
        use encore_lib::metapb::bucket::StorageClass as Declared;
        use encore_lib::runtimepb::bucket::StorageClass as Runtime;
        let binding = || BucketBinding::Gcs {
            cloud_name: "external".to_string(),
            endpoint: None,
            anonymous: false,
            key_prefix: None,
            public_base_url: None,
        };
        for (versioned, declared, runtime) in [
            (true, Declared::Cold, Runtime::Cold),
            (false, Declared::Auto, Runtime::Auto),
            (false, Declared::Standard, Runtime::Unspecified),
        ] {
            let mut meta = meta_with_buckets(&[("images", false)]);
            let bucket = meta
                .data
                .resources
                .as_mut()
                .unwrap()
                .buckets
                .get_mut("images")
                .unwrap();
            bucket.versioned = versioned;
            bucket.storage_class = declared as i32;
            let mut bindings = ResourceBindings::default();
            bindings.objects.insert("images".to_string(), binding());
            let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
                .resource_bindings(Arc::new(bindings))
                .for_service("svc");

            let resources = cfg.infra.unwrap().resources.unwrap();
            let rb = &resources.bucket_clusters[0].buckets[0];
            assert_eq!(rb.cloud_name, "external");
            assert_eq!(rb.versioned, Some(versioned));
            assert_eq!(rb.default_storage_class, runtime as i32, "{declared:?}");
        }
    }

    #[test]
    fn remaps_sql_database_to_external_server() {
        let meta = meta_with(&["users"], &["users-db", "orders-db"]);
        let mut bindings = ResourceBindings::default();
        bindings.postgres.insert(
            "users-db".to_string(),
            SqlBinding::Postgres {
                host: "db.example.com:5432".to_string(),
                database: "users_prod".to_string(),
                user: Some("app".to_string()),
                password: Some(SqlPassword::Env(SecretRef {
                    env: "DB_PASS".to_string(),
                })),
                sslmode: Some(SslMode::Require),
            },
        );
        let cfg = RuntimeConfigGenerator::new(&meta, EnvDesc::local("app", "app"), "d")
            .resource_bindings(Arc::new(bindings))
            .sql_cluster("127.0.0.1:5432", [conn("users-db"), conn("orders-db")])
            .for_service("users");

        let infra = cfg.infra.unwrap();
        let resources = infra.resources.unwrap();
        // One external cluster (users-db) plus the local proxy cluster (orders-db).
        assert_eq!(resources.sql_clusters.len(), 2);

        let ext = resources
            .sql_clusters
            .iter()
            .find(|c| c.rid == "cluster:users-db")
            .expect("external cluster");
        assert_eq!(ext.servers[0].host, "db.example.com:5432");
        assert!(
            ext.servers[0]
                .tls_config
                .as_ref()
                .is_some_and(|tls| tls.require_tls),
            "sslmode=require → TLS, required"
        );
        assert_eq!(ext.databases[0].cloud_name, "users_prod");

        let local = resources
            .sql_clusters
            .iter()
            .find(|c| c.rid == "cluster:local")
            .expect("local cluster");
        let names: Vec<&str> = local
            .databases
            .iter()
            .map(|d| d.encore_name.as_str())
            .collect();
        assert_eq!(names, ["orders-db"]);

        // The external role authenticates with the env-sourced password.
        let creds = infra.credentials.unwrap();
        let role = creds
            .sql_roles
            .iter()
            .find(|r| r.username == "app")
            .expect("external role");
        assert_eq!(
            role.password.as_ref().unwrap().source,
            Some(secret_data::Source::Env("DB_PASS".to_string()))
        );
    }

    #[test]
    fn ensure_valid_nsq_name_passes_through_or_hashes() {
        // Valid names are unchanged.
        assert_eq!(ensure_valid_nsq_name("orders"), "orders");
        assert_eq!(ensure_valid_nsq_name("my-topic_1.v2"), "my-topic_1.v2");
        // Invalid characters and over-long names are deterministically remapped.
        let mapped = ensure_valid_nsq_name("bad name!");
        assert!(mapped.starts_with("enc_"), "mapped: {mapped}");
        assert_eq!(mapped, ensure_valid_nsq_name("bad name!"));
        assert!(ensure_valid_nsq_name(&"x".repeat(65)).starts_with("enc_"));
    }
}
