//! Cutting the runtime config a container is started with into the slice each
//! of its processes is handed.
//!
//! The supervisor decodes the injected config once and gives every Encore
//! process a complete `RuntimeConfig` of its own, narrowed to that process's
//! job:
//!
//! - a **service** gets nearly everything, rewritten to reach the container's
//!   own gateway and infra proxy instead of the outside world, only the
//!   secrets given to it, only the frontends and gateways its code names and
//!   those it hosts, only the ClickHouse databases its code uses with the
//!   users of the levels it uses them at, and no env vars, which the
//!   supervisor sets in its environment instead ([`crate::env_vars`]);
//! - the **gateway**, the container's edge, gets what it routes and verifies
//!   with, and its telemetry config, and no infrastructure credentials;
//! - a **gateway program** gets a service's slice, plus its own gateway,
//!   which reaches services itself rather than through the edge, and no keys
//!   ([`for_gateway_program`]);
//! - a **worker** gets its service's slice, naming the Worker, with no routes
//!   ([`for_worker`]);
//! - the **infra proxy** gets the SQL clusters and their credentials, and
//!   nothing else.
//!
//! No slice holds both the signing keys — service-to-service and the
//! platform's — and the SQL credentials: services and gateway programs lose
//! the keys, the gateway and the infra proxy never see each other's secrets.
//!
//! In a container whose edge has an egress endpoint, services are pointed at
//! it for every other service. In one that has none, they reach the services
//! beside them on loopback, and every other one where the deployer said. SQL
//! is redirected only when the container runs the infra proxy.

use std::collections::{BTreeMap, BTreeSet};

use crate::pb;
use crate::pb::infrastructure::{Credentials, Resources};
use crate::pb::service_auth::{AuthMethod, EncoreAuth, NoopAuth};
use crate::pb::service_discovery::Location;

/// The username a service's placeholder SQL roles carry. The infra proxy
/// trusts its loopback clients and ignores it.
pub const PLACEHOLDER_SQL_USERNAME: &str = "encore";

/// The password a service's placeholder SQL roles carry, ignored likewise.
pub const PLACEHOLDER_SQL_PASSWORD: &str = "encore";

/// Where the container's own processes listen, as the supervisor assigned
/// them, the endpoints its services declare, and the metrics, Request Context
/// fields and configs the app declares.
#[derive(Debug, Clone, Default)]
pub struct Addresses {
    /// The edge's egress endpoint, as `host:port`, if the container has
    /// one.
    pub egress: Option<String>,

    /// The infra proxy's Postgres listener, as `host:port`, if the container
    /// runs one.
    pub sql: Option<String>,

    /// Every service this container runs, by encore name, and the `host:port`
    /// its process listens on.
    pub services: BTreeMap<String, String>,

    /// The routes of every endpoint each of those services declares, by
    /// encore name, from the container spec.
    pub routes: BTreeMap<String, Vec<pb::hosted_service::Route>>,

    /// The metrics the app declares, from the container spec.
    pub metrics: Vec<pb::Metric>,

    /// The Request Context fields the app declares, from the container spec.
    pub reqctx_fields: Vec<pb::ReqctxField>,

    /// The push socket of each process here that consumes push
    /// subscriptions, by process id: a service's encore name for its main
    /// process, or a Worker's id, `<service>.<worker>`. Where the process
    /// takes their messages, and the gateway delivers them.
    pub push_sockets: BTreeMap<String, String>,

    /// The Workers this container runs, by id (`<service>.<worker>`), each
    /// with its service and its name.
    pub workers: BTreeMap<String, (String, String)>,

    /// The runtime config's config values, each with the schema the
    /// container spec declares for it: see [`app_configs`].
    pub app_configs: Vec<pb::AppConfig>,

    /// The frontends, gateways and ClickHouse databases each service's code
    /// names, by the service's encore name, from the container spec: of the
    /// runtime config's, all its processes are given besides the frontend
    /// and gateway it hosts.
    pub named: BTreeMap<String, Named>,
}

/// The frontends and gateways a service's code looks up the URL of, by name,
/// and the ClickHouse databases it uses: its usage of them, as the app's
/// metadata records it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Named {
    pub frontends: BTreeSet<String>,
    pub gateways: BTreeSet<String>,
    /// By encore name, with the highest level the service uses each at.
    pub clickhouse_databases: BTreeMap<String, ClickHouseAccess>,
}

/// The level a service uses a ClickHouse database at. Each holds the one
/// below it: a writer reads too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ClickHouseAccess {
    Read,
    Write,
    Admin,
}

impl ClickHouseAccess {
    /// The level a container spec's use records; a use recording none is a
    /// writer's.
    pub fn from_pb(access: pb::click_house_database_use::Access) -> Self {
        use pb::click_house_database_use::Access;
        match access {
            Access::Read => ClickHouseAccess::Read,
            Access::Unspecified | Access::Write => ClickHouseAccess::Write,
            Access::Admin => ClickHouseAccess::Admin,
        }
    }

    pub fn to_pb(self) -> pb::click_house_database_use::Access {
        use pb::click_house_database_use::Access;
        match self {
            ClickHouseAccess::Read => Access::Read,
            ClickHouseAccess::Write => Access::Write,
            ClickHouseAccess::Admin => Access::Admin,
        }
    }
}

/// Why a runtime config's config values do not fit the image.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("the runtime config gives a value for config {0}, which the app does not declare")]
    Undeclared(String),
    #[error("the runtime config gives config {0} two values")]
    Twice(String),
    #[error(
        "the runtime config gives config {0} a value without naming the service it is given to, \
         and several services declare their own config of that name"
    )]
    Unowned(String),
}

/// The config values `injected` gives, each with the schema `declared` — the
/// container spec's configs — has for it, whatever schema `injected` had: the
/// image's code reads the value, so its schema is the one the value must
/// satisfy. A value for a config the image's app does not declare means the
/// values were meant for another app, or name a config wrongly, so it is
/// refused rather than ignored. A declared config without a value is left
/// out: its code defaults apply.
///
/// A config name has one scope across the app, so a value's declaration is
/// the one of its name; when several services each declare their own, the one
/// of the service the value names. Each is given to the services `injected`
/// names, which must be ones its declaration is for, or, when it names none, as
/// an infra config's shared values do, to those `declared` does. A declaration
/// has one value: two values of a shared or global config are refused whatever
/// services they name, since they would let services read two values of one
/// app-wide config, as are two of one service's own.
pub fn app_configs(
    injected: &pb::RuntimeConfig,
    declared: &[pb::AppConfig],
) -> Result<Vec<pb::AppConfig>, ConfigError> {
    let values = injected
        .infra
        .iter()
        .flat_map(|i| &i.resources)
        .flat_map(|r| &r.app_configs);
    let mut out: Vec<pb::AppConfig> = Vec::new();
    // The declarations given a value: each has one, so a shared or global
    // config holds one value app-wide, whichever services it is given to.
    let mut valued = BTreeSet::new();
    for value in values {
        // A config name has one scope across the app: its declaration, or,
        // when several services each declare their own, the one of the service
        // the value names. A value is given only to services its declaration
        // is for.
        let covers = |d: &pb::AppConfig| {
            d.services.iter().any(|s| s == crate::EVERY_SERVICE)
                || value.services.iter().all(|s| d.services.contains(s))
        };
        let decls: Vec<(usize, &pb::AppConfig)> = declared
            .iter()
            .enumerate()
            .filter(|(_, d)| d.encore_name == value.encore_name)
            .collect();
        let (index, decl) = match decls.as_slice() {
            [] => return Err(ConfigError::Undeclared(config_label(value))),
            _ if value.services.is_empty() && decls.len() > 1 => {
                return Err(ConfigError::Unowned(config_label(value)));
            }
            _ => decls
                .iter()
                .copied()
                .find(|(_, d)| covers(d))
                .ok_or_else(|| ConfigError::Undeclared(config_label(value)))?,
        };
        let services = match value.services.is_empty() {
            true => decl.services.clone(),
            false => value.services.clone(),
        };
        let given = pb::AppConfig {
            json_schema: decl.json_schema.clone(),
            services,
            ..value.clone()
        };
        // One value per declaration: a second, whatever services it names,
        // would have two services read two values of one app-wide config, or
        // one service two of its own.
        if !valued.insert(index) {
            return Err(ConfigError::Twice(config_label(&given)));
        }
        out.push(given);
    }
    Ok(out)
}

/// How a config is named in messages: `"checkout"`, or `"checkout" (for
/// orders)` when the value names the services it is given to.
fn config_label(config: &pb::AppConfig) -> String {
    match config.services.is_empty() {
        true => format!("{:?}", config.encore_name),
        false => format!(
            "{:?} (for {})",
            config.encore_name,
            config.services.join(", ")
        ),
    }
}

/// The slice handed to the process serving `service`.
///
/// Of the frontends and gateways, it holds those `service`'s code names
/// ([`Addresses::named`]), the frontend it hosts, naming it as its
/// `service`, and the gateway it hosts, named after it (parser ADR 0008),
/// whether its code names them or not. No default gateway is added: that
/// would change every service's slice with the app's default.
///
/// Its hosted service carries its own routes, from the image as the metrics
/// are: each names its endpoint, and an endpoint written with the API
/// framework its handler, which the service's program binds its methods by
/// (parser ADR 0023).
pub fn for_service(
    injected: &pb::RuntimeConfig,
    service: &str,
    addrs: &Addresses,
) -> pb::RuntimeConfig {
    let mut cfg = injected.clone();
    let deployment = cfg.deployment.get_or_insert_with(Default::default);

    // Exactly this service, keeping whatever tuning the deployer gave it.
    let hosted = deployment
        .hosted_services
        .iter()
        .find(|hosted| hosted.name == service)
        .cloned()
        .unwrap_or_else(|| pb::HostedService {
            name: service.to_string(),
            ..Default::default()
        });
    // The supervisor's, whatever the deployer said; its routes the image's,
    // which its program binds its API framework handlers by.
    let hosted = pb::HostedService {
        push_socket: addrs.push_sockets.get(service).cloned(),
        routes: addrs.routes.get(service).cloned().unwrap_or_default(),
        ..hosted
    };
    deployment.hosted_services = vec![hosted];
    deployment.hosted_gateways.clear();
    // The supervisor's: their destinations carry credentials.
    if let Some(observability) = deployment.observability.as_mut() {
        observability.logs.clear();
    }
    // The image's, whatever the deployer declared.
    deployment.metrics = addrs.metrics.clone();
    deployment.reqctx_fields = addrs.reqctx_fields.clone();
    if let Some(resources) = cfg.infra.as_mut().and_then(|i| i.resources.as_mut()) {
        // With the image's schemas, and only the configs given to this
        // service: another service's own, or a shared one it does not read,
        // never reaches its process.
        resources.app_configs = addrs.app_configs.clone();
        resources.app_configs.retain(|config| {
            config
                .services
                .iter()
                .any(|s| s == crate::EVERY_SERVICE || s == service)
        });
        // Only the secrets given to this service: another service's own, or a
        // shared one it does not read, never reaches its process.
        resources.app_secrets.retain(|secret| {
            secret
                .services
                .iter()
                .any(|s| s == crate::EVERY_SERVICE || s == service)
        });
        // Its environment holds its own, set by the supervisor; the config
        // holds every service's.
        resources.env_vars.clear();
        // Only the frontends and gateways its code names, and the ones it
        // hosts, which a gateway program serves and a frontend's server is
        // reached at (gateway ADR 0005): what it is given changes only with
        // its own source, so another one coming, going or moving leaves it
        // as it is.
        let named = addrs.named.get(service);
        resources.frontends.retain(|frontend| {
            frontend.service == service
                || named.is_some_and(|n| n.frontends.contains(&frontend.encore_name))
        });
        resources.gateways.retain(|gateway| {
            gateway.encore_name == service
                || named.is_some_and(|n| n.gateways.contains(&gateway.encore_name))
        });
    }

    // The gateway has already verified inbound calls, and signs outbound ones,
    // so the service does neither. Without a gateway no call reaches it, and
    // it holds no keys to sign with.
    deployment.auth_methods = vec![noop()];

    let discovery = deployment
        .service_discovery
        .get_or_insert_with(Default::default);
    match &addrs.egress {
        // Every service in the app is reached through the gateway,
        // co-located ones included. The path-segment form is what the egress
        // endpoint routes on.
        Some(egress) => {
            let names: BTreeSet<String> = discovery
                .services
                .keys()
                .chain(addrs.services.keys())
                .cloned()
                .collect();
            discovery.services = names
                .into_iter()
                .map(|name| {
                    let location = Location {
                        base_url: format!("http://{egress}/{name}"),
                        auth_methods: Vec::new(),
                    };
                    (name, location)
                })
                .collect();
        }
        // The services beside it on loopback, and every other at the base
        // URL the deployer gave it. All unsigned: the gateway alone signs,
        // so the service holds none of the keys the deployer signs calls to
        // other containers with.
        None => {
            for location in discovery.services.values_mut() {
                location.auth_methods.clear();
            }
            for (name, addr) in &addrs.services {
                let location = Location {
                    base_url: format!("http://{addr}"),
                    auth_methods: Vec::new(),
                };
                discovery.services.insert(name.clone(), location);
            }
        }
    }
    // The gateways other containers serve are the gateway's to relay to, with
    // keys that sign the relays: a service neither relays nor holds them.
    discovery.gateways.clear();

    if let Some(resources) = cfg.infra.as_mut().and_then(|i| i.resources.as_mut()) {
        // A service reads gateway base URLs through the metadata API, but a
        // route table is the gateway's alone, and it is large.
        for gateway in &mut resources.gateways {
            gateway.routes.clear();
        }
    }

    // The gateway verifies requests from the platform, with keys services
    // do not hold.
    cfg.encore_platform = None;

    let no_databases = BTreeMap::new();
    let databases = addrs
        .named
        .get(service)
        .map_or(&no_databases, |n| &n.clickhouse_databases);
    narrow_clickhouse(&mut cfg, service, databases);

    if let Some(sql) = &addrs.sql {
        point_sql_at_proxy(&mut cfg, sql);
    }
    cfg
}

/// The slice handed to the process of `worker`, a Worker of `service` (parser
/// ADR 0014): its service's ([`for_service`]), the frontends and gateways
/// among it, as it runs its service's code, its hosted service naming the
/// Worker, with no routes, as it serves none, and its own push socket. Its
/// graceful shutdown is the runtime config's, which its deployer sets from the
/// Worker's `shutdown_timeout` as far as its compute allows.
pub fn for_worker(
    injected: &pb::RuntimeConfig,
    service: &str,
    worker: &str,
    addrs: &Addresses,
) -> pb::RuntimeConfig {
    let mut cfg = for_service(injected, service, addrs);
    let deployment = cfg
        .deployment
        .as_mut()
        .expect("a service's slice has a deployment");
    let id = format!("{service}.{worker}");
    for hosted in &mut deployment.hosted_services {
        hosted.worker = Some(worker.to_string());
        hosted.routes.clear();
        hosted.push_socket = addrs.push_sockets.get(&id).cloned();
    }
    cfg
}

/// Assigns the subscriptions in `cfg` to the processes `assigned` says
/// consume them (`ContainerSpec.worker_subscriptions`, parser ADR 0014): a
/// listed one to its Worker, with its service where `cfg` names none, and
/// every other to its service's main process, whatever `cfg` said. The
/// assignment is the code's, so the image's wins.
pub fn assign_workers(cfg: &mut pb::RuntimeConfig, assigned: &[pb::WorkerSubscription]) {
    let subscriptions = cfg
        .infra
        .iter_mut()
        .flat_map(|i| i.resources.iter_mut())
        .flat_map(|r| r.pubsub_clusters.iter_mut())
        .flat_map(|c| c.subscriptions.iter_mut());
    for sub in subscriptions {
        let worker = assigned.iter().find(|a| {
            a.topic == sub.topic_encore_name && a.subscription == sub.subscription_encore_name
        });
        match worker {
            Some(worker) => {
                if sub.service_name.is_empty() {
                    sub.service_name = worker.service.clone();
                }
                sub.worker = Some(worker.worker.clone());
            }
            None => sub.worker = None,
        }
    }
}

/// The hosted services listing each Worker in `addrs` with a push socket,
/// as the gateway delivers its pushes to it: its service's name, the
/// Worker's, and the socket.
fn worker_push_sockets(addrs: &Addresses) -> impl Iterator<Item = pb::HostedService> + '_ {
    addrs.workers.iter().filter_map(|(id, (service, worker))| {
        Some(pb::HostedService {
            name: service.clone(),
            worker: Some(worker.clone()),
            push_socket: Some(addrs.push_sockets.get(id)?.clone()),
            ..Default::default()
        })
    })
}

/// Where a gateway program takes its gateway's requests (build ADR 0007).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramPort {
    /// Behind the supervisor's front, which takes the external port and
    /// passes the program its gateway's public requests, and nothing else.
    BehindFront,
    /// On the external port itself, as the container's one gateway: it also
    /// answers healthz, takes the container's Pub/Sub pushes and verifies
    /// calls from other containers, as the edge would.
    External,
}

/// The slice handed to the gateway program of `service`, the service hosting
/// a gateway (parser ADR 0008), which takes its gateway's requests as `port`
/// says.
///
/// A service's slice ([`for_service`]): it is the one service the slice
/// hosts, with its resources, its secrets and SQL through the infra proxy,
/// and service discovery pointing its code at the egress endpoint for every
/// service, as a service's code is, so that the calls its Middleware makes
/// are signed by the edge. Plus:
///
/// - **its gateway**, named after its service, in `hosted_gateways` as the
///   injected config names it, with its routes and CORS policy;
/// - **its service's routes**, in its hosted service as in any service's
///   slice, which its gateway also names and captures the requests it hands
///   the service by;
/// - **what its gateway serves by** (`gateway_program`, `encore_gateway` ADR
///   0002), which no SDK reads: where it sends what it routes, which it
///   dials itself rather than through egress — every service in the
///   container at its loopback address, with `noop`, and every other at its
///   base URL with the method its calls are signed with, but none of that
///   method's keys, as the program has the supervisor's signing service sign
///   them — and the other services in the container, which it need not sign
///   for, with their routes, which it names and captures the requests it
///   hands them by. On the **external port**, with their push sockets too,
///   for pushes, as the edge's slice has them, and the Workers here with
///   push sockets, each as its service's name and the Worker's;
/// - on the external port, the deployment's auth methods, without keys, the
///   signing service verifying calls with them, and the platform's requests
///   with the platform's keys, which no program's slice holds. Behind the
///   front, it verifies nothing, and its auth methods are `noop`, as a
///   service's are.
pub fn for_gateway_program(
    injected: &pb::RuntimeConfig,
    service: &str,
    addrs: &Addresses,
    port: ProgramPort,
) -> pb::RuntimeConfig {
    let mut cfg = for_service(injected, service, addrs);
    let injected_deployment = injected.deployment.clone().unwrap_or_default();
    let injected_gateways = injected
        .infra
        .as_ref()
        .and_then(|i| i.resources.as_ref())
        .map(|r| r.gateways.as_slice())
        .unwrap_or_default();
    let own = injected_gateways.iter().find(|g| g.encore_name == service);

    if let (Some(own), Some(resources)) =
        (own, cfg.infra.as_mut().and_then(|i| i.resources.as_mut()))
        && let Some(gateway) = resources
            .gateways
            .iter_mut()
            .find(|g| g.encore_name == own.encore_name)
    {
        gateway.routes = own.routes.clone();
    }

    let deployment = cfg
        .deployment
        .as_mut()
        .expect("a service's slice has a deployment");
    // As the injected config names it: by rid, or locally by name.
    deployment.hosted_gateways = injected_deployment
        .hosted_gateways
        .iter()
        .filter(|hosted| own.is_some_and(|g| **hosted == g.rid || **hosted == g.encore_name))
        .cloned()
        .collect();

    // Its gateway's view: the services here on loopback, as the edge dials
    // them, and every other where the deployer said, without the keys.
    let mut forwarding = injected_deployment
        .service_discovery
        .clone()
        .unwrap_or_default();
    for location in forwarding.services.values_mut() {
        location.auth_methods = location.auth_methods.iter().map(without_keys).collect();
    }
    // Relaying to the gateways other containers serve is the edge's, and so
    // are the keys that sign the relays.
    forwarding.gateways.clear();
    for (name, addr) in &addrs.services {
        let location = Location {
            base_url: format!("http://{addr}"),
            auth_methods: vec![noop()],
        };
        forwarding.services.insert(name.clone(), location);
    }
    let colocated = addrs
        .services
        .keys()
        .filter(|name| *name != service)
        // Its gateway names and captures the requests it hands them by
        // their routes.
        .map(|name| pb::HostedService {
            name: name.clone(),
            routes: addrs.routes.get(name).cloned().unwrap_or_default(),
            push_socket: match port {
                ProgramPort::External => addrs.push_sockets.get(name).cloned(),
                ProgramPort::BehindFront => None,
            },
            ..Default::default()
        })
        .chain(match port {
            ProgramPort::External => worker_push_sockets(addrs).collect(),
            ProgramPort::BehindFront => Vec::new(),
        })
        .collect();
    deployment.gateway_program = Some(pb::GatewayProgram {
        service_discovery: Some(forwarding),
        colocated_services: colocated,
    });

    if port == ProgramPort::External {
        deployment.auth_methods = injected_deployment
            .auth_methods
            .iter()
            .map(without_keys)
            .collect();
    }
    cfg
}

/// The slice handed to the gateway.
///
/// Built by keeping what the gateway needs rather than removing what it does
/// not, so a field added to the config later stays out until someone decides
/// the gateway should have it.
pub fn for_gateway(injected: &pb::RuntimeConfig, addrs: &Addresses) -> pb::RuntimeConfig {
    let injected_deployment = injected.deployment.clone().unwrap_or_default();
    let resources = injected
        .infra
        .as_ref()
        .and_then(|i| i.resources.clone())
        .unwrap_or_default();

    // The resolution view: services run here are reached on loopback,
    // unsigned; every other service as the deployer said.
    let mut discovery = injected_deployment.service_discovery.unwrap_or_default();
    for (name, addr) in &addrs.services {
        discovery.services.insert(
            name.clone(),
            Location {
                base_url: format!("http://{addr}"),
                auth_methods: vec![noop()],
            },
        );
    }

    pb::RuntimeConfig {
        environment: injected.environment.clone(),
        infra: Some(pb::Infrastructure {
            resources: Some(Resources {
                gateways: resources.gateways,
                // No frontend: the edge serves none (gateway ADR 0008), and
                // the CORS policies it applies list their frontends' origins
                // already.
                // Push subscriptions reach the gateway and are routed by each
                // subscription's service. Topics are the SDK's business.
                pubsub_clusters: resources
                    .pubsub_clusters
                    .into_iter()
                    .map(|cluster| pb::PubSubCluster {
                        topics: Vec::new(),
                        ..cluster
                    })
                    .collect(),
                // Declarations only, no secret material: the signing keys may
                // resolve through them.
                secret_providers: resources.secret_providers,
                ..Default::default()
            }),
            credentials: None,
        }),
        deployment: Some(pb::Deployment {
            hosted_gateways: injected_deployment.hosted_gateways,
            // The services running beside it, which it reaches on loopback
            // and reports on in healthz, names the routes of calls to by
            // their endpoints, and delivers pushes to at their push sockets.
            // No tuning: that is theirs. Then the Workers it delivers
            // pushes to, each naming its service and itself.
            hosted_services: addrs
                .services
                .keys()
                .map(|name| pb::HostedService {
                    name: name.clone(),
                    routes: addrs.routes.get(name).cloned().unwrap_or_default(),
                    push_socket: addrs.push_sockets.get(name).cloned(),
                    ..Default::default()
                })
                .chain(worker_push_sockets(addrs))
                .collect(),
            // The inbound keys: the gateway is the process that verifies them.
            auth_methods: injected_deployment.auth_methods,
            service_discovery: Some(discovery),
            // The gateway records the edge span of every external request,
            // makes its head-sampling decision, and records request
            // durations: the traces and metrics destinations and the
            // sampling ratio, and what describes the deployment in the
            // resource. No logs destinations or providers: their keys are
            // the supervisor's.
            observability: injected_deployment.observability.map(|mut obs| {
                obs.logs.clear();
                obs
            }),
            deploy_id: injected_deployment.deploy_id,
            revision: injected_deployment.revision,
            // Its healthz holds back the container's readiness until the
            // container can reach the network outside it.
            egress_readiness: injected_deployment.egress_readiness,
            ..Default::default()
        }),
        // The keys platform-signed requests are verified with: the gateway
        // verifies them.
        encore_platform: injected
            .encore_platform
            .as_ref()
            .filter(|p| !p.platform_signing_keys.is_empty())
            .map(|p| pb::EncorePlatform {
                platform_signing_keys: p.platform_signing_keys.clone(),
                encore_cloud: None,
            }),
    }
}

/// The slice handed to the infra proxy: the SQL clusters and the credentials
/// to reach them, and nothing else.
///
/// Built by keeping, like [`for_gateway`].
pub fn for_infra_proxy(injected: &pb::RuntimeConfig) -> pb::RuntimeConfig {
    let resources = injected
        .infra
        .as_ref()
        .and_then(|i| i.resources.clone())
        .unwrap_or_default();
    let credentials = injected
        .infra
        .as_ref()
        .and_then(|i| i.credentials.clone())
        .unwrap_or_default();

    let sql_cert_rids: BTreeSet<String> = credentials
        .sql_roles
        .iter()
        .filter_map(|role| role.client_cert_rid.clone())
        .collect();

    pb::RuntimeConfig {
        environment: injected.environment.clone(),
        infra: Some(pb::Infrastructure {
            resources: Some(Resources {
                sql_clusters: resources.sql_clusters,
                // Role passwords may resolve through them.
                secret_providers: resources.secret_providers,
                ..Default::default()
            }),
            credentials: Some(Credentials {
                client_certs: credentials
                    .client_certs
                    .into_iter()
                    .filter(|cert| sql_cert_rids.contains(&cert.rid))
                    .collect(),
                sql_roles: credentials.sql_roles,
                ..Default::default()
            }),
        }),
        deployment: None,
        encore_platform: None,
    }
}

/// The service slice exposes a separate proxy route for replica traffic.
pub const SQL_REPLICA_PROXY_SUFFIX: &str = "/infra-proxy-replica";

/// Points every SQL cluster at the infra proxy, and swaps the SQL credentials
/// for placeholders.
///
/// The proxy holds the real credentials and trusts its loopback clients, so
/// the service keeps its roles — its connection pools reference them by rid —
/// but with a placeholder username and password, and no client certificate or
/// other way of authenticating.
fn point_sql_at_proxy(cfg: &mut pb::RuntimeConfig, sql: &str) {
    let Some(infra) = cfg.infra.as_mut() else {
        return;
    };

    if let Some(resources) = infra.resources.as_mut() {
        for cluster in &mut resources.sql_clusters {
            let replica = cluster.servers.iter().any(|s| {
                matches!(
                    s.kind(),
                    pb::ServerKind::ReadReplica | pb::ServerKind::HotStandby
                )
            });
            cluster.servers = vec![pb::SqlServer {
                rid: format!("{}/infra-proxy", cluster.rid),
                host: sql.to_string(),
                kind: pb::ServerKind::Primary as i32,
                tls_config: None,
            }];
            if replica {
                // Both targets use the same local listener with distinct database names.
                cluster.servers.push(pb::SqlServer {
                    rid: format!("{}{SQL_REPLICA_PROXY_SUFFIX}", cluster.rid),
                    host: sql.to_string(),
                    kind: pb::ServerKind::ReadReplica as i32,
                    tls_config: None,
                });
            }
            for database in &mut cluster.databases {
                // The proxy routes on the database's encore name.
                database.cloud_name = database.encore_name.clone();
            }
        }
    }

    if let Some(credentials) = infra.credentials.as_mut() {
        let sql_cert_rids: BTreeSet<String> = credentials
            .sql_roles
            .iter()
            .filter_map(|role| role.client_cert_rid.clone())
            .collect();
        // ClickHouse is reached directly too, with its users' own.
        let redis_cert_rids: BTreeSet<String> = credentials
            .redis_roles
            .iter()
            .filter_map(|role| role.client_cert_rid.clone())
            .chain(
                credentials
                    .clickhouse_users
                    .iter()
                    .filter_map(|user| user.client_cert_rid.clone()),
            )
            .collect();

        for role in &mut credentials.sql_roles {
            role.username = PLACEHOLDER_SQL_USERNAME.to_string();
            role.password = Some(pb::SecretData {
                source: Some(pb::secret_data::Source::Embedded(
                    PLACEHOLDER_SQL_PASSWORD.as_bytes().to_vec(),
                )),
                ..Default::default()
            });
            role.client_cert_rid = None;
            role.auth_method = pb::SqlAuthMethod::Password as i32;
        }

        // Only certificates nothing but SQL used: Redis and ClickHouse are
        // still reached directly, with their own.
        credentials.client_certs.retain(|cert| {
            !sql_cert_rids.contains(&cert.rid) || redis_cert_rids.contains(&cert.rid)
        });
    }
}

/// Keeps of `cfg`'s ClickHouse databases those `service`'s code uses, as
/// `uses` says, each with only the users of the levels up to the one it is
/// used at, and its role for `service` alone; of the ClickHouse users, only
/// those a kept database names; and of the client certificates, only those
/// something kept authenticates with. ClickHouse is
/// reached directly, with the users' own passwords, so a service holding
/// another's users could act as it.
fn narrow_clickhouse(
    cfg: &mut pb::RuntimeConfig,
    service: &str,
    uses: &BTreeMap<String, ClickHouseAccess>,
) {
    let Some(infra) = cfg.infra.as_mut() else {
        return;
    };
    let mut kept_users = BTreeSet::new();
    if let Some(resources) = infra.resources.as_mut() {
        for cluster in &mut resources.clickhouse_clusters {
            cluster.databases.retain_mut(|db| {
                let Some(access) = uses.get(&db.encore_name) else {
                    return false;
                };
                keep_users_up_to(db, *access);
                db.service_roles.retain(|name, _| name == service);
                kept_users.extend(
                    [&db.read_user_rid, &db.write_user_rid, &db.admin_user_rid]
                        .into_iter()
                        .filter(|rid| !rid.is_empty())
                        .cloned(),
                );
                true
            });
        }
        resources
            .clickhouse_clusters
            .retain(|cluster| !cluster.databases.is_empty());
    }
    if let Some(credentials) = infra.credentials.as_mut() {
        credentials
            .clickhouse_users
            .retain(|user| kept_users.contains(&user.rid));
        // Only the certificates something kept authenticates with: a user,
        // a SQL or a Redis role, all that name one.
        let used: BTreeSet<String> = credentials
            .sql_roles
            .iter()
            .filter_map(|role| role.client_cert_rid.clone())
            .chain(
                credentials
                    .redis_roles
                    .iter()
                    .filter_map(|role| role.client_cert_rid.clone()),
            )
            .chain(
                credentials
                    .clickhouse_users
                    .iter()
                    .filter_map(|user| user.client_cert_rid.clone()),
            )
            .collect();
        credentials
            .client_certs
            .retain(|cert| used.contains(&cert.rid));
    }
}

/// Clears the users of `db` that a handle at `access` or below never
/// authenticates as. A level without a user uses the next level up that has
/// one, so a higher level's user stays when a level kept falls back to it.
fn keep_users_up_to(db: &mut pb::ClickHouseDatabase, access: ClickHouseAccess) {
    let top = match access {
        ClickHouseAccess::Read => 0,
        ClickHouseAccess::Write => 1,
        ClickHouseAccess::Admin => 2,
    };
    let rids = [
        &mut db.read_user_rid,
        &mut db.write_user_rid,
        &mut db.admin_user_rid,
    ];
    let mut keep = [false; 3];
    for level in 0..=top {
        if let Some(user) = (level..3).find(|&i| !rids[i].is_empty()) {
            keep[user] = true;
        }
    }
    for (rid, keep) in rids.into_iter().zip(keep) {
        if !keep {
            rid.clear();
        }
    }
}

/// `auth` as a method's name only: an `encore-auth` method without its keys.
fn without_keys(auth: &pb::ServiceAuth) -> pb::ServiceAuth {
    match &auth.auth_method {
        Some(AuthMethod::EncoreAuth(_)) => pb::ServiceAuth {
            auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
                auth_keys: Vec::new(),
            })),
        },
        _ => auth.clone(),
    }
}

fn noop() -> pb::ServiceAuth {
    pb::ServiceAuth {
        auth_method: Some(AuthMethod::Noop(NoopAuth {})),
    }
}

#[cfg(test)]
mod tests;
