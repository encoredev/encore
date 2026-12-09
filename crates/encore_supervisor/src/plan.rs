//! Deciding how each process in the image is run, and what the supervisor
//! serves itself.
//!
//! [`plan`] is pure: it takes the spec, the injected runtime config, the
//! supervisor's own environment and a way to find a port that can be listened
//! on, and says what to start. Everything that touches the host lives in
//! [`crate::supervise`] and [`crate::edge`].
//!
//! # Services
//!
//! The image holds the services a container can run; the runtime config's
//! `hosted_services` says which of them this one runs ([`hosted`]). An empty
//! list runs none of them. A gateway program runs where its service is
//! hosted, as a service does. The infra proxy and the sidecars belong to the
//! image, and always run.
//!
//! # The edge
//!
//! The supervisor is the container's edge (build ADR 0007), serving the
//! gateway core in process ([`Edge`]): the egress endpoint, where services
//! send their calls to every other service, always; and the external port
//! (`$ENCORE_LISTEN_ADDR`, else every interface on `$PORT`, else on the
//! spec's, else on 8080) for the public, Pub/Sub pushes,
//! healthz and calls from other containers, unless a gateway program owns
//! it. It serves the hosted gateways without code itself, and is the
//! **front** of those with code, passing their requests to their programs.
//!
//! # Gateway programs
//!
//! A gateway program serves the gateway its service hosts, with Middleware.
//! When the container hosts that gateway alone, and service discovery names
//! no gateway in another container for the edge to relay to (gateway ADR
//! 0004), the program owns the external port, and answers healthz, pushes,
//! calls from other containers and requests from the platform itself. A
//! service hosting a frontend changes nothing: the edge serves no frontend
//! (gateway ADR 0008). Otherwise it listens on a unix socket in the edge's
//! directory, behind the front ([`GATEWAY_LISTEN_ENV`]).
//! Either way it holds no signing keys: the supervisor's signing service
//! signs and verifies calls for it, and verifies the platform's requests, on
//! another socket there ([`SIGNING_SOCKET_ENV`]). Its
//! gateway dials the services it forwards to itself; its code calls services
//! through the egress endpoint, as a service's does, which signs them
//! (`slice::for_gateway_program`).
//!
//! # Addresses
//!
//! The egress endpoint, the infra proxy, and every service get a loopback
//! port: an ephemeral one, which the OS picks, unless the spec sets
//! `ListenDefaults.egress`, `ListenDefaults.sql` or
//! `ListenDefaults.service_port_base`, which theirs are probed upward from.
//! Several containers may share the loopback interface, as a Cloud Run
//! instance's do, and a port is bound only once the plan is made: two
//! containers probing the same fixed defaults would both find them free,
//! while the OS never picks a port another container is listening on.
//! Services reach every other service, co-located or not, through the egress
//! endpoint, and their SQL databases through the infra proxy.
//!
//! A service with Pub/Sub push subscriptions also gets a push socket, a unix
//! socket in the supervisor's push directory, which the edge delivers their
//! messages to ([`push_sockets`]). Its slice, and the edge's, name it
//! (`HostedService.push_socket`).
//!
//! # Environment
//!
//! A process starts from the supervisor's own environment, minus the variables
//! that describe the container rather than the process ([`STRIPPED_ENV`]),
//! and minus the secrets it must not hold ([`withhold`]). Signing keys reach
//! no process: the supervisor alone signs and verifies
//! ([`signing_key_secrets`]). In an image with an infra proxy, SQL
//! credentials reach only the proxy ([`sql_credential_secrets`]). A service's
//! process, and a gateway program's, is given the app secrets given to it,
//! of the SQL credentials only those it reads itself, and of the ClickHouse
//! users' credentials those of the users its slice keeps, but none another
//! service is given alone ([`secrets_withheld_from`]). A secret is
//! withheld by itself where the runtime config reads it from a JSON key, so
//! the secrets sharing its variable still reach the process, and with its
//! whole variable where it is read from all of it. Then, for a service's
//! processes — its main process, its gateway program and its Workers — the
//! env vars the runtime config gives the service ([`service_env`]), each
//! resolved as a secret is, or as a template with the values of the app
//! secrets given to the service in it, over the supervisor's variables of the
//! same name;
//! the secrets they are read from are withheld from every service's process,
//! since none reads them there. Then its build-time `env` from the spec,
//! which no env var may name, then —
//! for Encore's processes — what the supervisor decided: its slice of the
//! runtime config and its addresses, and a service's name. Sidecars get no
//! Encore configuration, and no env vars. A service is never given
//! Kubernetes' grace period ([`K8S_GRACE_ENV`]): the supervisor spends it for
//! the services ([`Plan::drain_delay`]).
//!
//! # Configs
//!
//! Each config value the runtime config gives is handed to the services with
//! the schema the spec declares for it ([`slice::app_configs`]): an infra
//! config holds values only. A value for a config the app does not declare
//! stops the container from starting.
//!
//! # Shutdown
//!
//! On a stop signal the edge starts draining first, or the gateway program
//! that owns the external port, and the services keep serving behind it for
//! [`Plan::drain_delay`], while load balancers stop routing to the
//! container. Then the services stop, each within `graceful_shutdown.total`
//! and a margin, a gateway program owning the port after them, and the edge
//! last, within [`EDGE_STOP_TIMEOUT`]. The logs drain after that, within
//! [`SHUTDOWN_TAIL`], all inside Kubernetes' grace period.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use encore_procmgr::{CommandSpec, Probe, Readiness, RestartPolicy, Unit, UnitName};
use encore_runtimecfg::{encoding, env_vars, pb, slice};
use pb::process::Role;
use pb::readiness_probe::Probe as ProbeKind;
use pb::restart_policy::Policy;

use crate::spec::{self, SpecError};
use crate::supervise::SHUTDOWN_TAIL;

/// The address a service listens on. On the supervisor itself it is the
/// external address, as a deployer sets it when several containers share a
/// network namespace and the port `PORT` would otherwise give each.
pub const LISTEN_ADDR_ENV: &str = "ENCORE_LISTEN_ADDR";

/// The name of the service a process serves: a service's, the service
/// hosting a gateway program's gateway, or the service whose Worker a
/// process runs.
pub const SERVICE_ENV: &str = "ENCORE_SERVICE";

/// The name of the Worker a process runs, within its service (parser ADR
/// 0014). Unset for every other process.
pub const WORKER_ENV: &str = "ENCORE_WORKER";

/// Where a gateway program takes its gateway's requests: `tcp:<host:port>`,
/// the external port on every interface, when it owns it; else
/// `unix:<path>`, a socket in the edge's directory, behind the front.
pub const GATEWAY_LISTEN_ENV: &str = "ENCORE_GATEWAY_LISTEN";

/// Set, to `1`, for a gateway program behind the front: its requests come
/// from the supervisor, which tells it the client's address in
/// `x-encore-client-ip`, and it answers its gateway's public requests only.
pub const GATEWAY_BEHIND_FRONT_ENV: &str = "ENCORE_GATEWAY_BEHIND_FRONT";

/// The unix socket of the supervisor's signing service, which signs a gateway
/// program's calls to other containers, and verifies calls to it from them
/// (`encore_gateway` ADR 0002).
pub const SIGNING_SOCKET_ENV: &str = "ENCORE_SIGNING_SOCKET";

/// The port a service listens on, for servers that read no Encore variables.
/// On the supervisor itself it is the external port, as orchestrators set it,
/// unless [`LISTEN_ADDR_ENV`] gives the external address.
pub const PORT_ENV: &str = "PORT";

/// How long Kubernetes waits after SIGTERM before it kills the container. What
/// stopping does not need is the [`Plan::drain_delay`].
///
/// A gateway program that owns the external port is given it, to bound its
/// drain if the supervisor never stops it. The services are not: the SDK
/// would keep accepting requests for part of it (see
/// `encore_sdk_core::shutdown`), a second wait after the supervisor's that
/// would run past the grace period.
pub const K8S_GRACE_ENV: &str = "ENCORE_K8S_GRACE_TERMINATION_SECONDS";

/// Variables the supervisor may be started with that no child inherits.
///
/// They describe the whole container. A child that read them would see
/// configuration meant for the supervisor: the SDK reads
/// `ENCORE_INFRA_CONFIG_PATH` *before* `ENCORE_RUNTIME_CONFIG`, so a leaked
/// path would make a service ignore its slice, and `PORT` and
/// `ENCORE_LISTEN_ADDR` are the external port, so a child that honoured them
/// would bind the edge's. The services are given both of their own. `ENCORE_LOG_FORMAT` and `ENCORE_NOLOG`
/// choose the supervisor's own output: a child prints the Encore log format,
/// which the log collector parses.
pub const STRIPPED_ENV: &[&str] = &[
    encore_runtimecfg::INFRA_CONFIG_PATH_ENV,
    encore_runtimecfg::RUNTIME_CONFIG_PATH_ENV,
    encore_runtimecfg::RUNTIME_CONFIG_ENV,
    "ENCORE_PROCESS_CONFIG",
    spec::SPEC_PATH_ENV,
    crate::log::LOG_DIR_ENV,
    PORT_ENV,
    LISTEN_ADDR_ENV,
    "ENCORE_LOG_FORMAT",
    "ENCORE_NOLOG",
];

const DEFAULT_EXTERNAL_PORT: u16 = 8080;
/// Port 0: an ephemeral port, which the OS picks.
const DEFAULT_EGRESS: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
/// Port 0: an ephemeral port, which the OS picks.
const DEFAULT_SQL: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

const DEFAULT_INITIAL_DELAY: Duration = Duration::from_millis(200);
const DEFAULT_MAX_DELAY: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RESTARTS: u32 = 5;
const DEFAULT_RESTART_WINDOW: Duration = Duration::from_secs(5 * 60);

const DEFAULT_READINESS_TIMEOUT: Duration = Duration::from_secs(60);
const READINESS_INTERVAL: Duration = Duration::from_millis(100);

/// How long a sidecar gets to stop after SIGTERM.
const SIDECAR_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the edge gets to finish the requests in flight once told to
/// stop, and to export its last edge spans. It has been draining since
/// shutdown began, so this is only the tail: the gateway core's in-flight
/// budget and its flush fit in it.
pub const EDGE_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long the infra proxy gets to stop. It stops after the services, its
/// clients, and exits as soon as it is told.
const INFRA_PROXY_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a service takes to shut down when its runtime config does not
/// say: the SDK's own default.
const SERVICE_SHUTDOWN_DEFAULT: Duration = encore_runtimecfg::DEFAULT_GRACEFUL_SHUTDOWN;

/// Added to a service's own shutdown time: the second the SDK waits before
/// forcing its exit, and a second of slack.
const STOP_MARGIN: Duration = Duration::from_secs(2);

/// The signing service's socket, in the edge's directory. Gateway programs'
/// sockets are named `gateway-<name>.sock` there, so no gateway's is it.
const SIGNING_SOCKET: &str = "signing.sock";

#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error(transparent)]
    Spec(#[from] SpecError),
    #[error("invalid {PORT_ENV} value {0:?}: expected a valid port number")]
    BadPort(String),
    #[error("invalid {LISTEN_ADDR_ENV} value {0:?}: expected host:port with a non-zero port")]
    BadListenAddr(String),
    #[error("container spec has invalid external port {0}")]
    BadExternalPort(u32),
    #[error(
        "runtime config assigns service {service:?} to this container, but this image only \
         includes: {image}"
    )]
    NotInImage { service: String, image: String },
    #[error(
        "runtime config assigns worker {worker:?} to this container, but this image only \
         includes: {image}"
    )]
    WorkerNotInImage { worker: String, image: String },
    #[error("no free loopback port starting at {from} for {what}")]
    NoFreePort { what: &'static str, from: u16 },
    #[error("no ephemeral loopback port available for {what}")]
    NoEphemeralPort { what: &'static str },
    #[error("container spec egress address {0:?} is not a valid host:port")]
    BadEgress(String),
    #[error("container spec SQL address {0:?} is not a valid host:port")]
    BadSql(String),
    #[error("cannot order processes: {0} is part of a cycle")]
    Cycle(String),
    #[error(
        "Pub/Sub push socket path {path} for service {service:?} exceeds the Unix socket length \
         limit; set TMPDIR to a shorter directory"
    )]
    PushSocketTooLong { service: String, path: String },
    #[error(transparent)]
    Config(#[from] slice::ConfigError),
    #[error("invalid runtime config environment variable: {0}")]
    EnvVar(#[from] env_vars::EnvVarError),
    #[error("invalid runtime config environment variable value: {0}")]
    EnvVarValue(#[from] env_vars::ValueError),
    #[error(
        "runtime config sets environment variable {name:?} for process {process:?}, which is \
         already set by the container image"
    )]
    EnvVarSetByImage { process: String, name: String },
}

/// What to start, in the spec's order, and what the supervisor serves.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub processes: Vec<Process>,
    /// How long the services keep serving once the container is told to stop,
    /// while the edge drains and load balancers stop routing to it. What
    /// Kubernetes' grace period leaves once every process has had as long as
    /// it may take to stop, wave by wave, the edge its [`EDGE_STOP_TIMEOUT`],
    /// and the logs their [`SHUTDOWN_TAIL`]; zero without one.
    pub drain_delay: Duration,
    /// The container's edge, which the supervisor serves itself.
    pub edge: Edge,
}

/// The container's edge: the gateway core, in the supervisor (build ADR
/// 0007).
#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    /// The external listener: [`LISTEN_ADDR_ENV`]'s address, else every
    /// interface. None when a gateway program owns the external port.
    pub external: Option<SocketAddr>,
    /// The egress endpoint, on loopback.
    pub egress: SocketAddr,
    /// The edge's slice of the runtime config: what it routes, signs and
    /// verifies with, the signing keys among it.
    pub slice: pb::RuntimeConfig,
    /// The hosted gateways the front passes to their programs, by name, with
    /// each program's socket.
    pub programs: BTreeMap<String, PathBuf>,
    /// The hosted gateways with code whose programs do not run here, which
    /// the front answers 503 for.
    pub missing_programs: BTreeSet<String>,
    /// Where the signing service listens, when a gateway program runs here.
    pub signing_socket: Option<PathBuf>,
    /// The Worker processes, by id: healthz reports the container unavailable
    /// until each has kept running a while
    /// (`encore_gateway::container::WorkerHealth`).
    pub workers: BTreeSet<String>,
}

/// How one process is run.
#[derive(Debug, Clone, PartialEq)]
pub struct Process {
    pub id: String,
    pub role: Role,
    /// The service it serves, for [`Role::Service`], the service hosting its
    /// gateway, for [`Role::GatewayProgram`], and the service whose Worker
    /// it runs, for [`Role::Worker`].
    pub service: Option<String>,
    /// The gateway it serves, for [`Role::GatewayProgram`].
    pub gateway: Option<String>,
    pub command: Vec<String>,
    pub working_dir: Option<PathBuf>,
    /// The complete environment it starts with, replacing the supervisor's.
    pub env: BTreeMap<String, String>,
    /// Where it listens, for the roles the supervisor assigns an address to.
    pub listen: Option<SocketAddr>,
    /// The unix socket it listens on: a gateway program's, behind the front.
    pub socket: Option<PathBuf>,
    /// Where it takes Pub/Sub pushes, for a service with push subscriptions.
    pub push_socket: Option<PathBuf>,
    pub restart: Restart,
    pub readiness: Option<Readiness>,
    /// The processes it starts after, and stops before.
    pub after: BTreeSet<String>,
    pub stop_timeout: Duration,
}

/// When and how quickly a process is restarted.
#[derive(Debug, Clone, PartialEq)]
pub struct Restart {
    pub policy: RestartPolicy,
    pub initial_delay: Duration,
    pub max_delay: Duration,
    /// How many restarts within `window` are allowed before giving up. `None`
    /// is unlimited.
    pub max_restarts: Option<u32>,
    pub window: Duration,
}

impl Plan {
    /// The processes as procmgr units, keyed by process id.
    pub fn units(&self) -> BTreeMap<UnitName, Unit> {
        self.processes
            .iter()
            .map(|p| (UnitName::new(p.id.clone()), p.unit()))
            .collect()
    }

    /// Process ids in an order that starts every process after the ones it
    /// runs after.
    pub fn start_order(&self) -> Vec<String> {
        let mut order = encore_procmgr::graph::shutdown_order(&self.units());
        order.reverse();
        order.into_iter().map(|name| name.0).collect()
    }

    /// The gateway program that owns the external port, if one does.
    pub fn port_owner(&self) -> Option<&Process> {
        self.processes
            .iter()
            .find(|p| p.role == Role::GatewayProgram && p.listen.is_some())
    }
}

impl Process {
    /// The procmgr unit that runs this process.
    pub fn unit(&self) -> Unit {
        let (program, args) = self
            .command
            .split_first()
            .expect("validated: every process has a command");
        let mut unit = Unit::new(
            self.id.as_str(),
            CommandSpec::new(program.clone(), args.iter().cloned()),
        );
        unit.description = Some(match (self.role, &self.service) {
            (Role::Service, Some(service)) => format!("service {service}"),
            (Role::GatewayProgram, Some(service)) => format!("gateway program {service}"),
            (Role::Worker, _) => format!("worker {}", self.id),
            (Role::InfraProxy, _) => "the infra proxy".to_string(),
            _ => format!("sidecar {}", self.id),
        });
        unit.base_env = Some(Arc::new(self.env.clone()));
        unit.working_dir = self.working_dir.clone();
        unit.dependencies.after = self
            .after
            .iter()
            .map(|a| UnitName::new(a.clone()))
            .collect();
        unit.restart = self.restart.policy;
        unit.restart_delay = self.restart.initial_delay;
        unit.restart_delay_max = Some(self.restart.max_delay);
        unit.max_restarts = self.restart.max_restarts;
        unit.restart_window = Some(self.restart.window);
        unit.readiness = self.readiness.clone();
        unit.stop_timeout = self.stop_timeout;
        unit
    }
}

/// Plan how to run `spec` in the environment `runtime` describes.
///
/// `env` is the supervisor's own environment. `push_dir` is the directory
/// push sockets go in, and `edge_dir` the one the signing service's and the
/// gateway programs' sockets go in. `probe` says what a loopback address can
/// be listened on as right now: itself, or, for port 0, with the port the OS
/// picks; nothing when it cannot be.
pub fn plan(
    spec: &pb::ContainerSpec,
    runtime: &pb::RuntimeConfig,
    env: &BTreeMap<String, String>,
    push_dir: &Path,
    edge_dir: &Path,
    mut probe: impl FnMut(SocketAddr) -> Option<SocketAddr>,
) -> Result<Plan, PlanError> {
    spec::validate(spec)?;
    check_hosted_services(spec, runtime)?;
    check_hosted_workers(spec, runtime)?;
    env_vars::check(runtime, spec.processes.iter().filter_map(spec::service_of))?;
    // Which process consumes each subscription is the image's to say.
    let mut assigned = runtime.clone();
    slice::assign_workers(&mut assigned, &spec.worker_subscriptions);
    let declared: BTreeMap<_, _> = spec
        .topics
        .iter()
        .map(|topic| (topic.name.as_str(), topic))
        .collect();
    let rules = |name: &str| declared.get(name).and_then(|t| t.payload_redaction.clone());
    for cluster in assigned
        .infra
        .iter_mut()
        .flat_map(|i| &mut i.resources)
        .flat_map(|r| &mut r.pubsub_clusters)
    {
        for topic in &mut cluster.topics {
            topic.payload_redaction = rules(&topic.encore_name);
            // The SDK publishes each message to an ordered topic with a key,
            // which it refuses on a topic its runtime config says is not.
            topic.ordered |= declared
                .get(topic.encore_name.as_str())
                .is_some_and(|t| t.ordered);
        }
        for sub in &mut cluster.subscriptions {
            sub.payload_redaction = rules(&sub.topic_encore_name);
        }
    }
    let runtime = &assigned;
    let app_configs = slice::app_configs(runtime, &spec.app_configs)?;
    let image = spec;
    let spec = &hosted(spec, runtime);

    let external = external_address(spec, env)?;
    let mut taken = BTreeSet::from([external.port()]);
    let egress = egress_address(spec, &mut taken, &mut probe)?;
    let infra_proxy = spec
        .processes
        .iter()
        .find(|p| p.role == Role::InfraProxy as i32)
        .map(|p| p.id.clone());
    let sql = match &infra_proxy {
        Some(_) => Some(sql_address(spec, &mut taken, &mut probe)?),
        None => None,
    };
    let addrs = service_addresses(spec, &mut taken, &mut probe)?;
    let push = push_sockets(spec, runtime, push_dir)?;

    // Which gateway each program serves, and where.
    let gateways = hosted_gateways(runtime);
    let running: BTreeSet<&str> = spec
        .processes
        .iter()
        .filter_map(spec::gateway_program)
        .collect();
    // A program owns the port only when its gateway is the one way in: a
    // gateway another container serves is reached through the edge, which
    // relays to it, and a program has no keys to sign the relay with.
    let relays = relayed_gateways(runtime, &gateways);
    let owner: Option<String> = match gateways.as_slice() {
        [only] if running.contains(only.as_str()) && !relays => Some(only.clone()),
        _ => None,
    };
    let program_sockets = program_sockets(spec, edge_dir);
    let with_code: BTreeSet<&str> = image
        .gateways_with_code
        .iter()
        .map(String::as_str)
        .chain(image.processes.iter().filter_map(spec::gateway_program))
        .collect();
    let signing_socket = (!running.is_empty()).then(|| edge_dir.join(SIGNING_SOCKET));

    let slice_addrs = slice::Addresses {
        egress: Some(egress.to_string()),
        sql: sql.map(|addr| addr.to_string()),
        services: addrs
            .iter()
            .map(|(service, addr)| (service.clone(), addr.to_string()))
            .collect(),
        routes: spec
            .processes
            .iter()
            .filter_map(|p| Some((spec::hosted_service(p)?.to_string(), p.routes.clone())))
            .collect(),
        metrics: spec.metrics.clone(),
        reqctx_fields: spec.reqctx_fields.clone(),
        push_sockets: push
            .iter()
            .map(|(process, path)| (process.clone(), path.display().to_string()))
            .collect(),
        workers: spec
            .processes
            .iter()
            .filter(|p| spec::worker(p).is_some())
            .map(|p| (p.id.clone(), (p.service.clone(), p.worker.clone())))
            .collect(),
        app_configs,
        named: named_by_services(spec),
    };
    let mut edge = Edge {
        external: match owner {
            Some(_) => None,
            None => Some(external),
        },
        egress,
        slice: slice::for_gateway(runtime, &slice_addrs),
        programs: gateways
            .iter()
            .filter(|gateway| owner.as_ref() != Some(*gateway))
            .filter_map(|gateway| Some((gateway.clone(), program_sockets.get(gateway)?.clone())))
            .collect(),
        missing_programs: gateways
            .iter()
            .filter(|g| with_code.contains(g.as_str()) && !running.contains(g.as_str()))
            .cloned()
            .collect(),
        signing_socket: signing_socket.clone(),
        workers: BTreeSet::new(),
    };

    let service_stop = service_stop_timeout(runtime);
    let inherited: BTreeMap<String, String> = env
        .iter()
        .filter(|(key, _)| !STRIPPED_ENV.contains(&key.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let early = early_sidecars(spec);
    // The supervisor alone signs and verifies. Without an infra proxy,
    // services dial their databases themselves.
    let keys = signing_key_secrets(runtime);
    let sql_credentials = match &infra_proxy {
        Some(_) => sql_credential_secrets(runtime),
        None => BTreeSet::new(),
    };
    let service_env = service_env(spec, runtime, env)?;
    let for_proxy = withhold(&inherited, &keys);
    let for_others = withhold(&inherited, &keys.union(&sql_credentials).cloned().collect());
    // A service's process, or a gateway program's, gets its own secrets and
    // none of another's.
    let for_service = |service: &str| {
        let clickhouse = clickhouse_users_of(&slice::for_service(runtime, service, &slice_addrs));
        let withheld = secrets_withheld_from(runtime, service, infra_proxy.is_some(), &clickhouse);
        withhold(&inherited, &keys.union(&withheld).cloned().collect())
    };

    let mut processes = Vec::with_capacity(spec.processes.len());
    for p in &spec.processes {
        let role = spec::role(p)?;
        let mut process = Process {
            id: p.id.clone(),
            role,
            service: None,
            gateway: None,
            command: p.command.clone(),
            working_dir: p.working_dir.as_ref().map(PathBuf::from),
            env: match role {
                Role::InfraProxy => for_proxy.clone(),
                Role::Service | Role::GatewayProgram => for_service(&p.id),
                Role::Worker => for_service(&p.service),
                Role::Unspecified | Role::Gateway => for_others.clone(),
            },
            listen: None,
            socket: None,
            push_socket: None,
            restart: restart(p.restart.as_ref()),
            readiness: None,
            after: p.after.iter().cloned().collect(),
            stop_timeout: SIDECAR_STOP_TIMEOUT,
        };
        // Over the supervisor's own; the image's are its own to set.
        if let Some(own) = spec::service_of(p).and_then(|s| service_env.get(s)) {
            if let Some(name) = own.keys().find(|name| p.env.contains_key(*name)) {
                return Err(PlanError::EnvVarSetByImage {
                    process: p.id.clone(),
                    name: name.clone(),
                });
            }
            process.env.extend(own.clone());
        }
        process
            .env
            .extend(p.env.iter().map(|(k, v)| (k.clone(), v.clone())));

        match role {
            Role::Service => {
                let service = p.id.clone();
                let addr = addrs[&service];
                let cfg = slice::for_service(runtime, &service, &slice_addrs);
                let env = &mut process.env;
                env.insert(
                    encore_runtimecfg::RUNTIME_CONFIG_ENV.to_string(),
                    encoding::encode_env_value(&cfg),
                );
                env.insert(LISTEN_ADDR_ENV.to_string(), addr.to_string());
                env.insert(PORT_ENV.to_string(), addr.port().to_string());
                env.insert(SERVICE_ENV.to_string(), service.clone());
                env.remove(K8S_GRACE_ENV);

                process.listen = Some(addr);
                process.push_socket = push.get(&service).cloned();
                process.readiness = Some(readiness(p.readiness.as_ref(), addr));
                process.stop_timeout = service_stop;
                // Services reach their databases through the infra proxy, so
                // it is up first and stopped last. A gateway program that
                // owns the external port is stopped after them, as the way in
                // the container drains through.
                process.after.extend(early.iter().cloned());
                process.after.extend(owner.iter().cloned());
                process.after.extend(infra_proxy.iter().cloned());
                process.service = Some(service);
            }
            Role::GatewayProgram => {
                let service = p.id.clone();
                let env = &mut process.env;
                let port = if owner.as_ref() == Some(&service) {
                    env.insert(GATEWAY_LISTEN_ENV.to_string(), format!("tcp:{external}"));
                    process.listen = Some(external);
                    // Probed from inside the container, so on the loopback of
                    // its family when it listens on every interface: one on
                    // `[::]` may take no IPv4 connections.
                    let probed = match external.ip() {
                        IpAddr::V4(ip) if ip.is_unspecified() => {
                            SocketAddr::from((Ipv4Addr::LOCALHOST, external.port()))
                        }
                        IpAddr::V6(ip) if ip.is_unspecified() => {
                            SocketAddr::from((Ipv6Addr::LOCALHOST, external.port()))
                        }
                        _ => external,
                    };
                    process.readiness = Some(readiness(p.readiness.as_ref(), probed));
                    slice::ProgramPort::External
                } else {
                    let socket = program_sockets[&service].clone();
                    env.insert(
                        GATEWAY_LISTEN_ENV.to_string(),
                        format!("unix:{}", socket.display()),
                    );
                    env.insert(GATEWAY_BEHIND_FRONT_ENV.to_string(), "1".to_string());
                    // Its drain is the front's.
                    env.remove(K8S_GRACE_ENV);
                    process.readiness = Some(unix_readiness(p.readiness.as_ref(), &socket));
                    process.socket = Some(socket);
                    slice::ProgramPort::BehindFront
                };
                let cfg = slice::for_gateway_program(runtime, &service, &slice_addrs, port);
                env.insert(
                    encore_runtimecfg::RUNTIME_CONFIG_ENV.to_string(),
                    encoding::encode_env_value(&cfg),
                );
                env.insert(SERVICE_ENV.to_string(), service.clone());
                if let Some(signing) = &signing_socket {
                    env.insert(
                        SIGNING_SOCKET_ENV.to_string(),
                        signing.display().to_string(),
                    );
                }

                process.push_socket = push.get(&service).cloned();
                process.stop_timeout = service_stop;
                // Its own resources may be SQL databases. It calls services
                // only as requests come, so it does not wait for them.
                process.after.extend(early.iter().cloned());
                process.after.extend(infra_proxy.iter().cloned());
                process.gateway = Some(service.clone());
                process.service = Some(service);
            }
            Role::InfraProxy => {
                let listen = sql.expect("assigned when the image has an infra proxy");
                let cfg = slice::for_infra_proxy(runtime);
                let env = &mut process.env;
                env.insert(
                    encore_runtimecfg::RUNTIME_CONFIG_ENV.to_string(),
                    encoding::encode_env_value(&cfg),
                );
                env.insert(LISTEN_ADDR_ENV.to_string(), listen.to_string());

                process.listen = Some(listen);
                process.readiness = Some(readiness(p.readiness.as_ref(), listen));
                process.stop_timeout = INFRA_PROXY_STOP_TIMEOUT;
            }
            Role::Worker => {
                let (service, worker) = (p.service.clone(), p.worker.clone());
                let cfg = slice::for_worker(runtime, &service, &worker, &slice_addrs);
                let env = &mut process.env;
                env.insert(
                    encore_runtimecfg::RUNTIME_CONFIG_ENV.to_string(),
                    encoding::encode_env_value(&cfg),
                );
                env.insert(SERVICE_ENV.to_string(), service.clone());
                env.insert(WORKER_ENV.to_string(), worker);
                env.remove(K8S_GRACE_ENV);

                // No address and no probe: it serves nothing, and is ready
                // once started.
                process.push_socket = push.get(&p.id).cloned();
                // The runtime config's, as a service's: its deployer sets it
                // from the Worker's shutdown_timeout, within what its compute
                // gives a container to stop.
                process.stop_timeout = service_stop;
                // As a service: its databases are reached through the infra
                // proxy, and its pushes through a port-owning program.
                process.after.extend(early.iter().cloned());
                process.after.extend(owner.iter().cloned());
                process.after.extend(infra_proxy.iter().cloned());
                process.service = Some(service);
            }
            Role::Unspecified | Role::Gateway => {}
        }
        processes.push(process);
    }

    edge.workers = processes
        .iter()
        .filter(|p| p.role == Role::Worker)
        .map(|p| p.id.clone())
        .collect();
    let mut plan = Plan {
        processes,
        drain_delay: Duration::ZERO,
        edge,
    };
    let units = plan.units();
    encore_procmgr::graph::validate_units(&units).map_err(|err| match err {
        encore_procmgr::ManagerError::DependencyCycle(name) => PlanError::Cycle(name.0),
        other => unreachable!("only `after` edges, which cannot dangle: {other}"),
    })?;
    if let Some(grace) = k8s_grace(env) {
        let stopping = stop_time(&units) + EDGE_STOP_TIMEOUT + SHUTDOWN_TAIL;
        plan.drain_delay = grace.saturating_sub(stopping);
    }
    Ok(plan)
}

/// The env vars the runtime config gives each service `spec` runs a process
/// of, by service, each value resolved as a secret is, or a template with the
/// values of the secrets given to the service in it ([`env_vars::resolve`]),
/// reading `env`, the supervisor's environment. A value given to every
/// service is each one's that no value of its own replaces
/// ([`env_vars::gives`]). Each is resolved once, or a template once per
/// service, since a service-scoped secret has a value per service, and only
/// where a service it is given to runs: one that fails to resolve fails the
/// plan, naming it but never its value.
fn service_env(
    spec: &pb::ContainerSpec,
    runtime: &pb::RuntimeConfig,
    env: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, BTreeMap<String, String>>, PlanError> {
    let here: BTreeSet<&str> = spec.processes.iter().filter_map(spec::service_of).collect();
    let mut by_service: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for var in env_vars::of(runtime) {
        let services: Vec<&str> = here
            .iter()
            .copied()
            .filter(|s| env_vars::gives(runtime, var, s))
            .collect();
        if services.is_empty() {
            continue;
        }
        let lookup = |name: &str| env.get(name).cloned();
        let shared = match env_vars::is_template(var) {
            true => None,
            false => Some(env_vars::resolve(runtime, var, services[0], lookup)?),
        };
        for service in services {
            let value = match &shared {
                Some(value) => value.clone(),
                None => env_vars::resolve(runtime, var, service, lookup)?,
            };
            by_service
                .entry(service.to_string())
                .or_default()
                .insert(var.name.clone(), value);
        }
    }
    Ok(by_service)
}

/// The frontends and gateways each service in `spec` names, and the
/// ClickHouse databases it uses, by service: what its processes record of
/// its usage. A Worker runs its service's code, so
/// it names what its service does; the processes of one service are joined.
fn named_by_services(spec: &pb::ContainerSpec) -> BTreeMap<String, slice::Named> {
    let mut named: BTreeMap<String, slice::Named> = BTreeMap::new();
    for process in &spec.processes {
        let Some(service) = spec::service_of(process) else {
            continue;
        };
        let entry = named.entry(service.to_string()).or_default();
        entry.frontends.extend(process.frontends.iter().cloned());
        entry.gateways.extend(process.gateways.iter().cloned());
        for used in &process.clickhouse_databases {
            let access = slice::ClickHouseAccess::from_pb(used.access());
            let level = entry
                .clickhouse_databases
                .entry(used.database.clone())
                .or_insert(access);
            *level = (*level).max(access);
        }
    }
    named
}

/// The encore names of the gateways the runtime config hosts here, in its
/// order. It names them by rid, or locally by name; one it does not
/// configure is left out, as the edge leaves it out.
fn hosted_gateways(runtime: &pb::RuntimeConfig) -> Vec<String> {
    let configured = runtime
        .infra
        .iter()
        .flat_map(|i| &i.resources)
        .flat_map(|r| &r.gateways);
    let mut names = Vec::new();
    for hosted in runtime.deployment.iter().flat_map(|d| &d.hosted_gateways) {
        let found = configured
            .clone()
            .find(|g| &g.rid == hosted)
            .or_else(|| configured.clone().find(|g| &g.encore_name == hosted));
        if let Some(gateway) = found
            && !names.contains(&gateway.encore_name)
        {
            names.push(gateway.encore_name.clone());
        }
    }
    names
}

/// Whether the runtime config names a gateway another container serves,
/// one `hosted` does not include, which the edge relays public requests to.
fn relayed_gateways(runtime: &pb::RuntimeConfig, hosted: &[String]) -> bool {
    runtime
        .deployment
        .iter()
        .flat_map(|d| &d.service_discovery)
        .flat_map(|sd| sd.gateways.keys())
        .any(|name| !hosted.contains(name))
}

/// The socket each gateway program in `spec` listens on behind the front:
/// `gateway-<name>.sock` in `dir`, or, when that path is too long for a
/// socket, `<n>.gateway`, `n` the program's position among the processes.
fn program_sockets(spec: &pb::ContainerSpec, dir: &Path) -> BTreeMap<String, PathBuf> {
    spec.processes
        .iter()
        .enumerate()
        .filter_map(|(index, p)| Some((index, spec::gateway_program(p)?)))
        .map(|(index, gateway)| {
            let named = dir.join(format!("gateway-{gateway}.sock"));
            let path = if named.as_os_str().len() <= MAX_SOCKET_PATH {
                named
            } else {
                dir.join(format!("{index}.gateway"))
            };
            (gateway.to_string(), path)
        })
        .collect()
}

/// A secret the runtime config reads from the supervisor's environment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct EnvSecret {
    /// The variable it is read from.
    pub var: String,
    /// The JSON key it is read from in the variable, or none for the whole
    /// variable.
    pub key: Option<String>,
    /// How the variable is encoded, as read.
    pub encoding: i32,
}

impl EnvSecret {
    /// Whether withholding one of `self` and `other` withholds some of the
    /// other: the same key, or one of them is all of the variable.
    fn overlaps(&self, other: &EnvSecret) -> bool {
        self.var == other.var
            && (self.key.is_none() || other.key.is_none() || self.key == other.key)
    }
}

/// Where `data` is read from in the environment, if it is read from there.
fn env_secret(data: &pb::SecretData) -> Option<EnvSecret> {
    use pb::secret_data::{Source, SubPath};
    let Some(Source::Env(var)) = data.source.as_ref() else {
        return None;
    };
    Some(EnvSecret {
        var: var.clone(),
        key: data
            .sub_path
            .as_ref()
            .map(|SubPath::JsonKey(key)| key.clone()),
        encoding: data.encoding,
    })
}

/// `env` without `secrets`. A secret read from a JSON key is removed from its
/// variable, which keeps the rest and its encoding
/// ([`encore_runtimecfg::secretdata::without_keys`]). A variable is removed
/// whole when a secret is read from all of it, when its secrets are read with
/// different encodings, or when it does not hold a JSON object as they are
/// read: what is withheld is never handed out because it could not be
/// picked out.
fn withhold(
    env: &BTreeMap<String, String>,
    secrets: &BTreeSet<EnvSecret>,
) -> BTreeMap<String, String> {
    use pb::secret_data::Encoding;
    let mut by_var: BTreeMap<&str, Vec<&EnvSecret>> = BTreeMap::new();
    for secret in secrets {
        by_var.entry(&secret.var).or_default().push(secret);
    }

    let mut env = env.clone();
    for (var, secrets) in by_var {
        let Some(value) = env.get(var) else {
            continue;
        };
        let keys: Option<BTreeSet<&str>> = secrets.iter().map(|s| s.key.as_deref()).collect();
        let encodings: BTreeSet<i32> = secrets.iter().map(|s| s.encoding).collect();
        let rewritten = match (keys, encodings.into_iter().collect::<Vec<_>>().as_slice()) {
            (Some(keys), [encoding]) => Encoding::try_from(*encoding).ok().and_then(|encoding| {
                encore_runtimecfg::secretdata::without_keys(value, encoding, &keys).ok()
            }),
            _ => None,
        };
        match rewritten {
            Some(value) => env.insert(var.to_string(), value),
            None => env.remove(var),
        };
    }
    env
}

/// The signing keys the runtime config reads from the environment: the
/// deployment's own keys, those it signs calls to other containers with, and
/// the platform's. No process is given them: the supervisor signs and
/// verifies, for the services through its edge, and for gateway programs
/// through its signing service, the platform's requests included.
pub fn signing_key_secrets(runtime: &pb::RuntimeConfig) -> BTreeSet<EnvSecret> {
    use pb::service_auth::AuthMethod;

    let deployment = runtime.deployment.as_ref();
    let discovery = deployment.and_then(|d| d.service_discovery.as_ref());
    let discovered = discovery
        .into_iter()
        .flat_map(|d| d.services.values())
        .flat_map(|location| &location.auth_methods)
        .chain(
            discovery
                .into_iter()
                .flat_map(|d| d.gateways.values())
                .flat_map(|location| &location.auth_methods),
        );
    let calls = deployment
        .into_iter()
        .flat_map(|d| &d.auth_methods)
        .chain(discovered)
        .filter_map(|auth| match &auth.auth_method {
            Some(AuthMethod::EncoreAuth(encore_auth)) => Some(&encore_auth.auth_keys),
            _ => None,
        })
        .flatten();
    let platform = runtime
        .encore_platform
        .iter()
        .flat_map(|p| &p.platform_signing_keys);
    calls
        .chain(platform)
        .filter_map(|key| env_secret(key.data.as_ref()?))
        .collect()
}

/// The SQL credentials the runtime config reads from the environment — role
/// passwords, and the keys of the client certificates SQL roles present —
/// but none a service reads itself. Only the infra proxy, which dials the
/// databases, is given them.
pub fn sql_credential_secrets(runtime: &pb::RuntimeConfig) -> BTreeSet<EnvSecret> {
    let read = Reads::of(runtime);
    let every_secret: Vec<EnvSecret> = read.app_secrets.iter().map(|(s, _)| s.clone()).collect();
    read.sql
        .iter()
        .filter(|secret| {
            !read
                .by_every_service
                .iter()
                .chain(&every_secret)
                .any(|r| r.overlaps(secret))
        })
        .cloned()
        .collect()
}

/// What to withhold from the process of `service`, a service or a gateway
/// program, besides the signing keys: the SQL credentials, when an infra
/// proxy dials the databases, the app secrets not given to it, the
/// credentials of the ClickHouse users other than `clickhouse_users`, the
/// ones its slice keeps, and the secrets env vars' values are read from,
/// which the supervisor resolves for every service — but none it reads
/// itself. A secret given to one service,
/// sharing a variable or key with another secret, keeps that other secret
/// from the services it is given to only.
pub fn secrets_withheld_from(
    runtime: &pb::RuntimeConfig,
    service: &str,
    with_infra_proxy: bool,
    clickhouse_users: &BTreeSet<String>,
) -> BTreeSet<EnvSecret> {
    let read = Reads::of(runtime);
    let (clickhouse_reads, clickhouse_others): (Vec<_>, Vec<_>) = read
        .clickhouse
        .iter()
        .partition(|(_, user)| clickhouse_users.contains(user));
    let given = |services: &[String]| {
        services
            .iter()
            .any(|s| s == encore_runtimecfg::EVERY_SERVICE || s == service)
    };
    let reads: Vec<&EnvSecret> = read
        .by_every_service
        .iter()
        .chain(
            read.app_secrets
                .iter()
                .filter(|(_, services)| given(services))
                .map(|(secret, _)| secret),
        )
        .chain(clickhouse_reads.into_iter().map(|(secret, _)| secret))
        .collect();
    let others = read
        .app_secrets
        .iter()
        .filter(|(_, services)| !given(services))
        .map(|(secret, _)| secret);
    let sql = read.sql.iter().filter(|_| with_infra_proxy);
    sql.chain(others)
        .chain(clickhouse_others.into_iter().map(|(secret, _)| secret))
        .chain(&read.env_vars)
        .filter(|secret| !reads.iter().any(|r| r.overlaps(secret)))
        .cloned()
        .collect()
}

/// The ClickHouse users a service's slice `cfg` keeps, by rid.
fn clickhouse_users_of(cfg: &pb::RuntimeConfig) -> BTreeSet<String> {
    cfg.infra
        .iter()
        .flat_map(|i| &i.credentials)
        .flat_map(|c| &c.clickhouse_users)
        .map(|user| user.rid.clone())
        .collect()
}

/// Legacy and explicit auth headers share ownership; public headers read no secrets.
#[allow(deprecated)]
fn telemetry_secrets(
    headers: std::collections::HashMap<String, pb::SecretData>,
    auth: Option<pb::RequestAuth>,
) -> Vec<pb::SecretData> {
    let auth = match auth.and_then(|a| a.method) {
        Some(pb::request_auth::Method::Header(h)) => {
            h.headers.into_values().chain(h.value).collect()
        }
        _ => Vec::new(),
    };
    headers.into_values().chain(auth).collect()
}

/// The secrets the runtime config reads from the environment that the
/// supervisor may withhold, by who reads them.
struct Reads {
    /// Role passwords, and the keys of the client certificates SQL roles
    /// present: the infra proxy's, when there is one.
    sql: BTreeSet<EnvSecret>,
    /// What every service reads itself: Redis, which they dial directly, the
    /// keys of buckets, and telemetry request headers.
    by_every_service: Vec<EnvSecret>,
    /// The app secrets, with the services each is given to.
    app_secrets: Vec<(EnvSecret, Vec<String>)>,
    /// The values of the env vars the supervisor gives ([`env_vars::of`]),
    /// which it reads, and no service. One of a name it drops reads nothing.
    env_vars: Vec<EnvSecret>,
    /// ClickHouse users' passwords, and the keys of their client
    /// certificates, each with the user's rid: what the services whose slice
    /// keeps the user read, as they reach ClickHouse themselves.
    clickhouse: Vec<(EnvSecret, String)>,
}

#[allow(deprecated)]
impl Reads {
    fn of(runtime: &pb::RuntimeConfig) -> Reads {
        let Some(infra) = runtime.infra.as_ref() else {
            return Reads {
                sql: BTreeSet::new(),
                by_every_service: Vec::new(),
                app_secrets: Vec::new(),
                env_vars: Vec::new(),
                clickhouse: Vec::new(),
            };
        };
        let creds = infra.credentials.clone().unwrap_or_default();
        let resources = infra.resources.clone().unwrap_or_default();
        let certs_of = |rids: BTreeSet<&str>| -> Vec<&pb::SecretData> {
            creds
                .client_certs
                .iter()
                .filter(|cert| rids.contains(cert.rid.as_str()))
                .filter_map(|cert| cert.key.as_ref())
                .collect()
        };

        let sql_certs = creds
            .sql_roles
            .iter()
            .filter_map(|role| role.client_cert_rid.as_deref())
            .collect();
        let sql = creds
            .sql_roles
            .iter()
            .filter_map(|role| role.password.as_ref())
            .chain(certs_of(sql_certs))
            .filter_map(env_secret)
            .collect();

        use pb::bucket_cluster::Provider as Bucket;
        use pb::redis_role::Auth;
        use pb::telemetry_destination::Kind;
        let redis_certs = creds
            .redis_roles
            .iter()
            .filter_map(|role| role.client_cert_rid.as_deref())
            .collect();
        let redis = creds
            .redis_roles
            .iter()
            .filter_map(|role| match &role.auth {
                Some(Auth::AuthString(data)) => Some(data),
                Some(Auth::Acl(acl)) => acl.password.as_ref(),
                None => None,
            });
        let buckets =
            resources
                .bucket_clusters
                .iter()
                .filter_map(|cluster| match &cluster.provider {
                    Some(Bucket::S3(s3)) => s3.secret_access_key.as_ref(),
                    _ => None,
                });
        use encore_runtimecfg::observability::OtlpConfig;
        let metrics = runtime
            .deployment
            .iter()
            .filter_map(|d| d.observability.as_ref())
            .flat_map(|o| {
                o.tracing
                    .iter()
                    .map(OtlpConfig::otlp_destination)
                    .chain(o.metrics.iter().map(OtlpConfig::otlp_destination))
            })
            .flat_map(|d| match d.kind {
                Some(Kind::OtlpGrpc(g)) => telemetry_secrets(g.headers, g.auth),
                Some(Kind::OtlpHttp(h)) => telemetry_secrets(h.headers, h.auth),
                None => Vec::new(),
            })
            .filter_map(|s| env_secret(&s));
        let by_every_service = redis
            .chain(certs_of(redis_certs))
            .chain(buckets)
            .filter_map(env_secret)
            .chain(metrics)
            .collect();
        let app_secrets = resources
            .app_secrets
            .iter()
            .filter_map(|s| Some((env_secret(s.data.as_ref()?)?, s.services.clone())))
            .collect();
        let env_vars = env_vars::of(runtime)
            .filter_map(|v| env_secret(v.value.as_ref()?))
            .collect();
        let clickhouse = creds
            .clickhouse_users
            .iter()
            .flat_map(|user| {
                let key = user
                    .client_cert_rid
                    .as_deref()
                    .and_then(|rid| creds.client_certs.iter().find(|c| c.rid == rid))
                    .and_then(|cert| cert.key.as_ref());
                user.password
                    .iter()
                    .chain(key)
                    .filter_map(env_secret)
                    .map(|secret| (secret, user.rid.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        Reads {
            sql,
            by_every_service,
            app_secrets,
            env_vars,
            clickhouse,
        }
    }
}

/// The infra proxy's listener: the first free port from the spec's address
/// upward, or an ephemeral port on `127.0.0.1` when it sets none.
fn sql_address(
    spec: &pb::ContainerSpec,
    taken: &mut BTreeSet<u16>,
    probe: &mut impl FnMut(SocketAddr) -> Option<SocketAddr>,
) -> Result<SocketAddr, PlanError> {
    let from = match spec.listen.as_ref().map(|l| l.sql.as_str()) {
        None | Some("") => DEFAULT_SQL,
        Some(addr) => addr
            .parse()
            .map_err(|_| PlanError::BadSql(addr.to_string()))?,
    };
    first_free(from, "the infra proxy", taken, probe)
}

/// The edge's egress endpoint: the first free port from the spec's address
/// upward, or an ephemeral port on `127.0.0.1` when it sets none.
fn egress_address(
    spec: &pb::ContainerSpec,
    taken: &mut BTreeSet<u16>,
    probe: &mut impl FnMut(SocketAddr) -> Option<SocketAddr>,
) -> Result<SocketAddr, PlanError> {
    let from = match spec.listen.as_ref().map(|l| l.egress.as_str()) {
        None | Some("") => DEFAULT_EGRESS,
        Some(addr) => addr
            .parse()
            .map_err(|_| PlanError::BadEgress(addr.to_string()))?,
    };
    first_free(from, "the egress endpoint", taken, probe)
}

/// Each service's loopback address: the first free ports from the spec's
/// base up, or ephemeral ports when it sets none.
fn service_addresses(
    spec: &pb::ContainerSpec,
    taken: &mut BTreeSet<u16>,
    probe: &mut impl FnMut(SocketAddr) -> Option<SocketAddr>,
) -> Result<BTreeMap<String, SocketAddr>, PlanError> {
    // Port 0, unset, is an ephemeral port.
    let base = spec
        .listen
        .as_ref()
        .and_then(|l| u16::try_from(l.service_port_base).ok())
        .unwrap_or(0);
    let from = SocketAddr::from((Ipv4Addr::LOCALHOST, base));
    spec.processes
        .iter()
        .filter_map(spec::service)
        .map(|service| {
            let addr = first_free(from, "the services", taken, probe)?;
            Ok((service.to_string(), addr))
        })
        .collect()
}

/// The longest push socket path used: a unix socket's path is at most 104
/// bytes on macOS, and 108 on Linux, with its terminating NUL.
const MAX_SOCKET_PATH: usize = 100;

/// The push socket of each process in `spec` that consumes Pub/Sub push
/// subscriptions, by process id: a service's main process, for the push
/// subscriptions of its service no Worker consumes, and a Worker's, for
/// those assigned to it (`runtime` has them assigned). `<id>.sock` in `dir`,
/// or, when that path is too long for a socket, `<n>.push`, `n` the
/// process's position among the processes. A service may be named anything,
/// `0` too, but no name ends a path in `.push` rather than `.sock`, so the
/// two never meet. When `dir` is so long that even `<n>.push` is too long, no
/// socket could be bound there, so the plan fails rather than leave the
/// process unable to take its pushes.
fn push_sockets(
    spec: &pb::ContainerSpec,
    runtime: &pb::RuntimeConfig,
    dir: &Path,
) -> Result<BTreeMap<String, PathBuf>, PlanError> {
    let pushed: BTreeSet<String> = runtime
        .infra
        .iter()
        .flat_map(|i| &i.resources)
        .flat_map(|r| &r.pubsub_clusters)
        .flat_map(|c| &c.subscriptions)
        .filter(|s| s.push_only)
        .map(|s| match s.worker.as_deref().filter(|w| !w.is_empty()) {
            Some(worker) => spec::worker_id(&s.service_name, worker),
            None => s.service_name.clone(),
        })
        .collect();
    spec.processes
        .iter()
        .enumerate()
        .filter_map(|(index, p)| {
            let id = spec::hosted_service(p).or_else(|| spec::worker(p))?;
            Some((index, id))
        })
        .filter(|(_, id)| pushed.contains(*id))
        .map(|(index, service)| {
            let named = dir.join(format!("{service}.sock"));
            let path = if named.as_os_str().len() <= MAX_SOCKET_PATH {
                named
            } else {
                dir.join(format!("{index}.push"))
            };
            if path.as_os_str().len() > MAX_SOCKET_PATH {
                return Err(PlanError::PushSocketTooLong {
                    service: service.to_string(),
                    path: path.display().to_string(),
                });
            }
            Ok((service.to_string(), path))
        })
        .collect()
}

/// How many ephemeral ports are asked for before giving up, when the OS
/// keeps picking ones already handed out.
const EPHEMERAL_ATTEMPTS: usize = 64;

/// The first free address at `from`'s host, from its port upward, skipping
/// ports already handed out; for port 0, an ephemeral port the OS picks that
/// was not handed out yet.
fn first_free(
    from: SocketAddr,
    what: &'static str,
    taken: &mut BTreeSet<u16>,
    probe: &mut impl FnMut(SocketAddr) -> Option<SocketAddr>,
) -> Result<SocketAddr, PlanError> {
    let addr = if from.port() == 0 {
        // The probe's listener is gone once it answers, so the OS may pick a
        // port again: one already handed out is asked for anew.
        (0..EPHEMERAL_ATTEMPTS)
            .filter_map(|_| probe(from))
            .find(|addr| addr.port() != 0 && !taken.contains(&addr.port()))
            .ok_or(PlanError::NoEphemeralPort { what })?
    } else {
        (from.port()..=u16::MAX)
            .filter(|port| !taken.contains(port))
            .map(|port| SocketAddr::new(from.ip(), port))
            .find(|&addr| probe(addr).is_some())
            .ok_or(PlanError::NoFreePort {
                what,
                from: from.port(),
            })?
    };
    taken.insert(addr.port());
    Ok(addr)
}

/// The address the container is reached on: `$ENCORE_LISTEN_ADDR`, which a
/// deployer sets when the container shares its network namespace with others
/// (a Cloud Run worker pool, which reserves `PORT`), else every interface on
/// [`external_port`].
fn external_address(
    spec: &pb::ContainerSpec,
    env: &BTreeMap<String, String>,
) -> Result<SocketAddr, PlanError> {
    if let Some(addr) = env.get(LISTEN_ADDR_ENV).filter(|a| !a.is_empty()) {
        return addr
            .parse::<SocketAddr>()
            .ok()
            .filter(|a| a.port() != 0)
            .ok_or_else(|| PlanError::BadListenAddr(addr.clone()));
    }
    Ok(SocketAddr::from((
        Ipv4Addr::UNSPECIFIED,
        external_port(spec, env)?,
    )))
}

/// The port the container is reached on: `$PORT`, which orchestrators set, or
/// the spec's default.
fn external_port(
    spec: &pb::ContainerSpec,
    env: &BTreeMap<String, String>,
) -> Result<u16, PlanError> {
    if let Some(port) = env.get(PORT_ENV).filter(|p| !p.is_empty()) {
        return port
            .parse::<u16>()
            .ok()
            .filter(|&port| port != 0)
            .ok_or_else(|| PlanError::BadPort(port.clone()));
    }
    match spec.listen.as_ref().map(|l| l.external_port) {
        None | Some(0) => Ok(DEFAULT_EXTERNAL_PORT),
        Some(port) => u16::try_from(port).map_err(|_| PlanError::BadExternalPort(port)),
    }
}

/// A service `hosted_services` names that the image lacks means the deployer
/// and the image disagree about what this container is.
fn check_hosted_services(
    spec: &pb::ContainerSpec,
    runtime: &pb::RuntimeConfig,
) -> Result<(), PlanError> {
    // A service with no main process is in the image by its Workers.
    let image: BTreeSet<&str> = spec.processes.iter().filter_map(spec::service_of).collect();
    let hosted = runtime.deployment.iter().flat_map(|d| &d.hosted_services);
    for hosted in hosted {
        if !image.contains(hosted.name.as_str()) {
            return Err(PlanError::NotInImage {
                service: hosted.name.clone(),
                image: if image.is_empty() {
                    "no services".to_string()
                } else {
                    image.into_iter().collect::<Vec<_>>().join(", ")
                },
            });
        }
    }
    Ok(())
}

/// A Worker `hosted_workers` names that the image lacks, as for a service.
fn check_hosted_workers(
    spec: &pb::ContainerSpec,
    runtime: &pb::RuntimeConfig,
) -> Result<(), PlanError> {
    let image: BTreeSet<&str> = spec.processes.iter().filter_map(spec::worker).collect();
    let hosted = runtime.deployment.iter().flat_map(|d| &d.hosted_workers);
    for worker in hosted {
        if !image.contains(worker.as_str()) {
            return Err(PlanError::WorkerNotInImage {
                worker: worker.clone(),
                image: if image.is_empty() {
                    "no workers".to_string()
                } else {
                    image.into_iter().collect::<Vec<_>>().join(", ")
                },
            });
        }
    }
    Ok(())
}

/// The spec narrowed to the services and gateway programs whose services
/// `hosted_services` names, which is none of them when it is empty, the
/// Workers `hosted_workers` names, and without gateway processes, which the
/// edge stands in for. An `after` on a process left out is dropped, so a
/// sidecar ordered after one still runs.
pub(crate) fn hosted(spec: &pb::ContainerSpec, runtime: &pb::RuntimeConfig) -> pb::ContainerSpec {
    let hosted: BTreeSet<&str> = runtime
        .deployment
        .iter()
        .flat_map(|d| &d.hosted_services)
        .map(|h| h.name.as_str())
        .collect();
    let workers: BTreeSet<&str> = runtime
        .deployment
        .iter()
        .flat_map(|d| &d.hosted_workers)
        .map(String::as_str)
        .collect();
    let gateway = |p: &pb::Process| p.role == Role::Gateway as i32;
    let unhosted: BTreeSet<&str> = spec
        .processes
        .iter()
        .filter(|p| {
            gateway(p)
                || spec::hosted_service(p).is_some_and(|service| !hosted.contains(service))
                || spec::worker(p).is_some_and(|worker| !workers.contains(worker))
        })
        .map(|p| p.id.as_str())
        .collect();

    let mut spec = spec.clone();
    spec.processes.retain(|p| !unhosted.contains(p.id.as_str()));
    for process in &mut spec.processes {
        process.after.retain(|a| !unhosted.contains(a.as_str()));
    }
    spec
}

/// The sidecars services and gateway programs start after: every one not
/// itself ordered after one of them, directly or through other sidecars.
fn early_sidecars(spec: &pb::ContainerSpec) -> BTreeSet<String> {
    let services: BTreeSet<&str> = spec
        .processes
        .iter()
        .filter_map(|p| spec::hosted_service(p).or_else(|| spec::worker(p)))
        .collect();
    let sidecars: Vec<&pb::Process> = spec
        .processes
        .iter()
        .filter(|p| p.role == Role::Unspecified as i32)
        .collect();

    let mut late: BTreeSet<&str> = BTreeSet::new();
    loop {
        let before = late.len();
        for sidecar in &sidecars {
            let after_a_service = sidecar
                .after
                .iter()
                .any(|a| services.contains(a.as_str()) || late.contains(a.as_str()));
            if after_a_service {
                late.insert(sidecar.id.as_str());
            }
        }
        if late.len() == before {
            break;
        }
    }
    sidecars
        .into_iter()
        .filter(|s| !late.contains(s.id.as_str()))
        .map(|s| s.id.clone())
        .collect()
}

fn restart(policy: Option<&pb::RestartPolicy>) -> Restart {
    let kind = policy.map(|p| Policy::try_from(p.policy).unwrap_or(Policy::Unspecified));
    Restart {
        policy: match kind {
            Some(Policy::Never) => RestartPolicy::Never,
            Some(Policy::OnFailure) => RestartPolicy::OnFailure,
            Some(Policy::Always | Policy::Unspecified) | None => RestartPolicy::Always,
        },
        initial_delay: policy
            .and_then(|p| duration(p.initial_delay.as_ref()))
            .unwrap_or(DEFAULT_INITIAL_DELAY),
        max_delay: policy
            .and_then(|p| duration(p.max_delay.as_ref()))
            .unwrap_or(DEFAULT_MAX_DELAY),
        max_restarts: match policy.and_then(|p| p.max_restarts) {
            None => Some(DEFAULT_MAX_RESTARTS),
            Some(0) => None,
            Some(n) => Some(n),
        },
        window: policy
            .and_then(|p| duration(p.window.as_ref()))
            .unwrap_or(DEFAULT_RESTART_WINDOW),
    }
}

fn readiness(probe: Option<&pb::ReadinessProbe>, addr: SocketAddr) -> Readiness {
    let timeout = probe
        .and_then(|p| duration(p.timeout.as_ref()))
        .unwrap_or(DEFAULT_READINESS_TIMEOUT);
    let probe = match probe.and_then(|p| p.probe.as_ref()) {
        Some(ProbeKind::Http(http)) => Probe::Http {
            addr,
            path: if http.path.starts_with('/') {
                http.path.clone()
            } else {
                format!("/{}", http.path)
            },
        },
        Some(ProbeKind::Tcp(_)) | None => Probe::Tcp(addr),
    };
    Readiness {
        probe,
        timeout: Some(timeout),
        interval: READINESS_INTERVAL,
        owned: true,
    }
}

/// A gateway program's readiness behind the front: whether its socket takes
/// connections, within the spec's timeout. A probe the spec names is of an
/// address, which a program on a socket has none of.
fn unix_readiness(probe: Option<&pb::ReadinessProbe>, socket: &Path) -> Readiness {
    let timeout = probe
        .and_then(|p| duration(p.timeout.as_ref()))
        .unwrap_or(DEFAULT_READINESS_TIMEOUT);
    Readiness {
        probe: Probe::Unix(socket.to_path_buf()),
        timeout: Some(timeout),
        interval: READINESS_INTERVAL,
        owned: true,
    }
}

/// How long a service gets to stop: as long as its runtime config gives it to
/// shut down, plus a margin.
fn service_stop_timeout(runtime: &pb::RuntimeConfig) -> Duration {
    let total = runtime
        .deployment
        .as_ref()
        .and_then(|d| d.graceful_shutdown.as_ref())
        .and_then(|g| duration(g.total.as_ref()))
        .unwrap_or(SERVICE_SHUTDOWN_DEFAULT);
    total + STOP_MARGIN
}

/// How long stopping every unit may take: wave by wave, each as long as its
/// slowest unit.
fn stop_time(units: &BTreeMap<UnitName, Unit>) -> Duration {
    encore_procmgr::graph::shutdown_waves(units)
        .iter()
        .filter_map(|wave| wave.iter().map(|name| units[name].stop_timeout).max())
        .sum()
}

/// Kubernetes' grace period, if the supervisor was told it.
fn k8s_grace(env: &BTreeMap<String, String>) -> Option<Duration> {
    env.get(K8S_GRACE_ENV)
        .and_then(|secs| secs.parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// A proto duration, unless unset or negative.
fn duration(d: Option<&prost_types::Duration>) -> Option<Duration> {
    d.and_then(|d| Duration::try_from(*d).ok())
}

#[cfg(test)]
mod tests;
