//! What a container gateway knows, built once from its runtime-config slice:
//! which gateways it hosts and how to tell their requests apart, which
//! gateways other containers serve and how to tell theirs apart, where every
//! service is and how calls to it are signed, which push subscriptions it
//! routes, and how it verifies calls between services and requests from the
//! platform.
//!
//! No frontend is picked by its host (gateway ADR 0008): a service hosting
//! one is reached through the gateways whose routes reach it, as any service
//! is, and its frontend's origins are data for its URL and for CORS.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

use encore_pubsub_push::Subscription as PushSubscription;
use encore_runtimecfg::pb;

use super::auth::{self, Method};

use crate::CorsHeadersConfig;
use crate::cors::{self, MetaHeaders};
use crate::csrf::CsrfPolicy;
use crate::middleware::Chain;
use crate::request_path::PathPolicy;
use crate::router::{Route, Router};

/// Everything the gateway routes by.
pub struct Tables {
    /// The gateways this container hosts, in the order their origins are
    /// matched.
    pub gateways: Vec<HostedGateway>,
    /// The gateways other containers serve, which a public request for one
    /// is relayed to, by name. Matched after the hosted ones; none in a
    /// gateway program, which relays nothing.
    pub remote_gateways: Vec<RemoteGateway>,
    /// Where each service is reached, by name.
    pub services: HashMap<String, ServiceTarget>,
    pub(super) lookups: super::forward::Lookups,
    /// The services this container runs.
    pub local: BTreeSet<String>,
    /// The service whose process this gateway is: a gateway program's own,
    /// which runs here, but answers no requests but the gateway's, so
    /// healthz probes no address of it. None for the supervisor's edge.
    pub own: Option<String>,
    /// Push subscriptions, by rid.
    pub push: HashMap<String, PushSubscription>,
    /// Where each process here with push subscriptions takes their
    /// messages: its push socket, by process id (its service's name for a
    /// main process, `<service>.<worker>` for a Worker's).
    pub push_sockets: HashMap<String, PathBuf>,
    /// The methods a call from another container is verified with: the
    /// deployment's auth methods. None refuses every call; `noop` lets in
    /// unsigned ones, as the app's where the public does not reach this
    /// container, else as public requests.
    pub(crate) inbound: Vec<Method>,
    /// Whether the public reaches this container, as its config says: it
    /// hosts a gateway, or relays to one elsewhere. A service hosting a
    /// frontend does not count: the public reaches it through a gateway
    /// (ADR 0008). Under `noop`, a call that is not signed is the app's only
    /// where the public does not reach (ADR 0007). Read from the config
    /// rather than from what is served, so a gateway that cannot be served
    /// still counts: a load balancer sends its requests here all the same.
    pub(crate) takes_public_requests: bool,
    /// How a request to each service is signed when it goes to another
    /// container: the first method its service discovery entry lists, or
    /// `noop` for none — the choice the services make. With `inbound`, empty
    /// in a gateway program, which holds no keys.
    pub(crate) signers: HashMap<String, Method>,
    /// How a public request relayed to each remote gateway is signed: the
    /// first method its service discovery entry lists, or `noop` for none.
    pub(crate) gateway_signers: HashMap<String, Method>,
    /// The keys requests from the platform are verified with. None refuses
    /// them all.
    pub(crate) platform: Vec<encore_reqauth::svcauth::EncoreAuthKey>,
}

/// One gateway this container serves the public for.
pub struct HostedGateway {
    pub name: String,
    /// The hosts of its origins.
    pub hosts: Vec<HostPattern>,
    /// Whether its origins include `*`: it serves the requests no
    /// component's origins match.
    pub catch_all: bool,
    pub cors: CorsHeadersConfig,
    /// How this gateway validates and normalizes public request paths (ADR 0009).
    pub paths: PathPolicy,
    /// Which unsafe requests from pages of other origins it refuses (ADR 0010).
    pub csrf: CsrfPolicy,
    /// The routes `router` is built from, which `middleware` is compiled
    /// against.
    pub routes: Vec<Route>,
    pub router: Router,
    /// The Middleware run on its routed requests; none until
    /// [`super::ContainerGateway::with_middleware`].
    pub middleware: Chain,
    /// Who serves its public requests: this gateway, until
    /// [`super::ContainerGateway::with_program`] says its program does.
    pub serving: Serving,
}

/// A gateway another container serves: a public request whose host picks it
/// is relayed there as it came.
pub struct RemoteGateway {
    pub name: String,
    /// The hosts of its origins.
    pub hosts: Vec<HostPattern>,
    /// Whether its origins include `*`.
    pub catch_all: bool,
    /// The container serving it.
    pub target: ServiceTarget,
}

/// What a public request's host picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picked {
    /// A gateway this container hosts, by its index in [`Tables::gateways`].
    Hosted(usize),
    /// A gateway another container serves, by its index in
    /// [`Tables::remote_gateways`].
    Remote(usize),
}

/// Who serves a hosted gateway's public requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Serving {
    /// This gateway: it routes them, with the gateway's CORS policy and
    /// Middleware, and records their edge spans.
    Here,
    /// The gateway's program (build ADR 0007), on the unix socket at this
    /// path. The external listener is then the program's **front**: it
    /// passes each request on as it came, but for the client's address in
    /// [`CLIENT_IP_HEADER`](crate::CLIENT_IP_HEADER), and the program does
    /// the rest.
    Program(PathBuf),
    /// A gateway with code whose program does not run in this container.
    /// Its requests are answered 503: served here they would reach its
    /// services past its Middleware.
    MissingProgram,
}

/// A host a gateway answers for: an origin's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPattern {
    /// `api.example.com`.
    Exact(String),
    /// `*.example.com`, stored as `.example.com`: any subdomain.
    Wildcard(String),
}

/// Where a service is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceTarget {
    pub tls: bool,
    /// The host to dial, and to name in `Host` and SNI.
    pub host: String,
    pub port: u16,
    /// The path of its base URL, without a trailing slash; empty for none.
    /// A request is sent under it, and whatever serves the base URL strips it
    /// before the target sees the request, as the run proxy does: routing,
    /// and the platform's signature, are on the path without it.
    pub base_path: String,
    /// Whether it runs in this container.
    pub local: bool,
}

impl ServiceTarget {
    /// `host:port`, as the `Host` header names it.
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

impl Tables {
    /// Builds the tables from a gateway slice. Returns them with warnings about
    /// configuration it could make no use of — an unknown hosted gateway, a
    /// route conflict, an unparsable service URL, an unusable signing key —
    /// and about `noop` among the deployment's auth methods, and what it lets
    /// in.
    pub fn build(cfg: &pb::RuntimeConfig) -> (Tables, Vec<String>) {
        Tables::build_with(cfg, Keys::Held)
    }

    /// Builds the tables from a gateway program's slice
    /// (`encore_runtimecfg::slice::for_gateway_program`), whose first hosted
    /// service is its own, and whose auth methods are names without keys: the
    /// signing service signs and verifies by them, so they are not read.
    pub fn for_program(cfg: &pb::RuntimeConfig) -> (Tables, Vec<String>) {
        Tables::build_with(cfg, Keys::Lent)
    }

    fn build_with(cfg: &pb::RuntimeConfig, keys: Keys) -> (Tables, Vec<String>) {
        let mut warnings = Vec::new();
        let env = cfg.environment.clone().unwrap_or_default();
        let deployment = cfg.deployment.clone().unwrap_or_default();
        let resources = cfg
            .infra
            .as_ref()
            .and_then(|i| i.resources.clone())
            .unwrap_or_default();

        let mut gateways = Vec::new();
        for hosted in &deployment.hosted_gateways {
            // Hosted gateways are named by rid; the local run names them by
            // their encore name, so either is accepted.
            let Some(gateway) = resources
                .gateways
                .iter()
                .find(|g| &g.rid == hosted)
                .or_else(|| resources.gateways.iter().find(|g| &g.encore_name == hosted))
            else {
                warnings.push(format!(
                    "hosted gateway {hosted:?} is not among the configured gateways; not serving it"
                ));
                continue;
            };
            match hosted_gateway(gateway) {
                Ok((hosted, conflicts)) => {
                    warnings.extend(
                        conflicts
                            .into_iter()
                            .map(|c| format!("gateway {}: {c}", hosted.name)),
                    );
                    gateways.push(hosted);
                }
                Err(err) => warnings.push(format!(
                    "gateway {}: {err:#}; not serving it",
                    gateway.encore_name
                )),
            }
        }

        // A gateway program's code hosts its own service alone; its gateway
        // is told the services beside it.
        let program = deployment.gateway_program.clone().unwrap_or_default();
        let hosted: Vec<&pb::HostedService> = deployment
            .hosted_services
            .iter()
            .chain(&program.colocated_services)
            .collect();
        // A Worker's entry names its service, which need not run here: it
        // is listed for its push socket alone.
        let local: BTreeSet<String> = hosted
            .iter()
            .filter(|s| s.worker.is_none())
            .map(|s| s.name.clone())
            .collect();
        let own = match keys {
            Keys::Held => None,
            Keys::Lent => deployment.hosted_services.first().map(|s| s.name.clone()),
        };
        let mut services = HashMap::new();
        let mut signers = HashMap::new();
        // A gateway program's gateway forwards by its own view, where its code
        // calls through egress.
        let discovery = program
            .service_discovery
            .as_ref()
            .or(deployment.service_discovery.as_ref());
        for (name, location) in discovery.iter().flat_map(|d| &d.services) {
            match parse_base_url(&location.base_url) {
                Some(mut target) => {
                    target.local = local.contains(name);
                    services.insert(name.clone(), target);
                }
                None => warnings.push(format!(
                    "service {name:?} has an unusable base URL {:?}; not routing to it",
                    location.base_url
                )),
            }
            if keys == Keys::Lent {
                continue;
            }
            let mut problems = Vec::new();
            let signer = match location.auth_methods.first() {
                None => Some(Arc::new(encore_reqauth::svcauth::Noop) as Method),
                Some(method) => auth::method(&env, method, &mut problems),
            };
            warnings.extend(
                problems
                    .into_iter()
                    .map(|p| format!("service {name:?}: {p}")),
            );
            if let Some(signer) = signer {
                signers.insert(name.clone(), signer);
            }
        }

        let mut problems = Vec::new();
        let inbound: Vec<Method> = match keys {
            Keys::Held => deployment
                .auth_methods
                .iter()
                .filter_map(|method| auth::method(&env, method, &mut problems))
                .collect(),
            Keys::Lent => Vec::new(),
        };
        warnings.extend(problems.into_iter().map(|p| format!("inbound auth: {p}")));

        // The gateways served elsewhere are the edge's alone to relay to: a
        // gateway program serves its own gateway, and holds no keys to sign
        // a relayed request with.
        let mut remote_gateways = Vec::new();
        let mut gateway_signers = HashMap::new();
        let elsewhere = match keys {
            Keys::Held => deployment
                .service_discovery
                .as_ref()
                .map(|d| d.gateways.clone())
                .unwrap_or_default(),
            Keys::Lent => HashMap::new(),
        };
        let mut elsewhere: Vec<_> = elsewhere.into_iter().collect();
        elsewhere.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (name, location) in elsewhere {
            if gateways.iter().any(|g| g.name == name) {
                continue;
            }
            let Some(target) = parse_base_url(&location.base_url) else {
                warnings.push(format!(
                    "gateway {name:?} has an unusable base URL {:?}; not relaying to it",
                    location.base_url
                ));
                continue;
            };
            let (hosts, catch_all) = hosts_of(&location.origins, &mut |problem| {
                warnings.push(format!("gateway {name:?}: {problem}"))
            });
            let mut problems = Vec::new();
            let signer = match location.auth_methods.first() {
                None => Some(Arc::new(encore_reqauth::svcauth::Noop) as Method),
                Some(method) => auth::method(&env, method, &mut problems),
            };
            warnings.extend(
                problems
                    .into_iter()
                    .map(|p| format!("gateway {name:?}: {p}")),
            );
            let Some(signer) = signer else {
                warnings.push(format!(
                    "gateway {name:?} has no usable auth method; not relaying to it"
                ));
                continue;
            };
            gateway_signers.insert(name.clone(), signer);
            remote_gateways.push(RemoteGateway {
                hosts,
                catch_all,
                name,
                target,
            });
        }

        // At most one catch-all: which would serve a request no origin
        // matches is otherwise ambiguous.
        let catch_alls: Vec<&str> = gateways
            .iter()
            .filter(|g| g.catch_all)
            .map(|g| g.name.as_str())
            .chain(
                remote_gateways
                    .iter()
                    .filter(|g| g.catch_all)
                    .map(|g| g.name.as_str()),
            )
            .collect();
        if let [first, _, ..] = catch_alls.as_slice() {
            warnings.push(format!(
                "several gateways are the catch-all (\"*\" in their origins): {}; requests \
                 matching no origin go to {first:?}",
                catch_alls.join(", ")
            ));
        }

        let push = encore_pubsub_push::subscriptions(cfg);
        let push_sockets = hosted
            .iter()
            .filter_map(|s| {
                let socket = s.push_socket.as_deref().filter(|p| !p.is_empty())?;
                let process = match &s.worker {
                    Some(worker) => format!("{}.{worker}", s.name),
                    None => s.name.clone(),
                };
                Some((process, PathBuf::from(socket)))
            })
            .collect();

        let platform = auth::platform_keys(cfg, &mut warnings);

        let takes_public_requests = !deployment.hosted_gateways.is_empty()
            || deployment
                .service_discovery
                .as_ref()
                .is_some_and(|d| !d.gateways.is_empty());
        if auth::accepts_unsigned(&inbound) {
            let handled = if takes_public_requests {
                "is handled as a public request, through the route table and without its \
                 caller's identity, since this container takes public requests"
            } else {
                "is trusted as one from the app, with the caller it names; anything that can \
                 reach this container's port can call any endpoint of its services"
            };
            warnings.push(format!(
                "inbound auth includes noop: a call from another container that is not signed \
                 {handled}"
            ));
        }

        let tables = Tables {
            lookups: Default::default(),
            gateways,
            remote_gateways,
            services,
            local,
            own,
            push,
            push_sockets,
            inbound,
            takes_public_requests,
            signers,
            gateway_signers,
            platform,
        };
        (tables, warnings)
    }

    /// The hosted gateway serving requests for `host`, when the host picks
    /// one here ([`pick`](Self::pick)).
    pub fn gateway_for(&self, host: Option<&str>) -> Option<&HostedGateway> {
        match self.pick(host)? {
            Picked::Hosted(i) => Some(&self.gateways[i]),
            Picked::Remote(_) => None,
        }
    }

    /// The gateway serving requests for `host`, by its origins' hosts: an
    /// exact host first, then the most specific pattern, then the catch-all,
    /// the gateway whose origins include `*`. At each step a gateway hosted
    /// here goes before one served elsewhere, which a pattern of its only
    /// beats by being more specific. None when nothing matches and there is
    /// no catch-all. Frontends' origins pick nothing (ADR 0008).
    pub fn pick(&self, host: Option<&str>) -> Option<Picked> {
        // A lone catch-all serves every request, even one without a Host.
        match (&self.gateways[..], &self.remote_gateways[..]) {
            ([g], []) if g.catch_all => return Some(Picked::Hosted(0)),
            ([], [g]) if g.catch_all => return Some(Picked::Remote(0)),
            ([], []) => return None,
            _ => {}
        }

        let here = self
            .gateways
            .iter()
            .enumerate()
            .map(|(i, g)| (Picked::Hosted(i), &g.hosts, g.catch_all));
        let elsewhere = self
            .remote_gateways
            .iter()
            .enumerate()
            .map(|(i, g)| (Picked::Remote(i), &g.hosts, g.catch_all));
        let mut gateways = here.chain(elsewhere);
        if let Some(host) = host.map(normalize_host) {
            // Look for an exact match before testing any wildcard suffixes.
            if let Some((picked, _, _)) = gateways.clone().find(|(_, hosts, _)| {
                hosts
                    .iter()
                    .any(|pattern| matches!(pattern, HostPattern::Exact(h) if h == host.as_ref()))
            }) {
                return Some(picked);
            }

            // Hosted gateways come first. Keep the first match on ties.
            let mut best: Option<(usize, Picked)> = None;
            for (picked, hosts, _) in gateways.clone() {
                for pattern in hosts {
                    if let HostPattern::Wildcard(suffix) = pattern
                        && best.is_none_or(|(len, _)| suffix.len() > len)
                        && host.ends_with(suffix.as_str())
                    {
                        best = Some((suffix.len(), picked));
                    }
                }
            }
            if let Some((_, picked)) = best {
                return Some(picked);
            }
        }
        gateways
            .find(|(_, _, catch_all)| *catch_all)
            .map(|(picked, _, _)| picked)
    }
}

/// Whether the gateway holds the keys calls between containers are signed
/// and verified with, or has them lent by the signing service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Keys {
    Held,
    Lent,
}

fn hosted_gateway(gateway: &pb::Gateway) -> anyhow::Result<(HostedGateway, Vec<String>)> {
    let default = pb::gateway::Cors::default();
    let cors = cors::config(
        gateway.cors.as_ref().unwrap_or(&default),
        MetaHeaders::none(),
    )?;
    let routes: Vec<Route> = gateway.routes.clone();
    let (router, conflicts) = Router::build(&routes);
    let mut problems = Vec::new();
    let (hosts, catch_all) = hosts_of(&gateway.origins, &mut |p| problems.push(p));
    Ok((
        HostedGateway {
            name: gateway.encore_name.clone(),
            hosts,
            catch_all,
            cors,
            paths: PathPolicy::from_proto(gateway.paths.as_ref()),
            csrf: CsrfPolicy::from_proto(gateway.csrf.as_ref())?,
            routes,
            router,
            middleware: Chain::none(),
            serving: Serving::Here,
        },
        conflicts.into_iter().chain(problems).collect(),
    ))
}

/// The hosts of `origins`, as they are matched, and whether they include
/// `*`, the catch-all. An entry that is not an origin is skipped, with what
/// is wrong with it given to `problem`.
fn hosts_of(origins: &[String], problem: &mut dyn FnMut(String)) -> (Vec<HostPattern>, bool) {
    use encore_runtimecfg::origins::{self, Host, Origin};
    let mut hosts = Vec::new();
    let mut catch_all = false;
    for entry in origins {
        match origins::parse(entry) {
            Ok(Origin::CatchAll) => catch_all = true,
            Ok(Origin::Origin { host, .. }) => {
                let host = match host {
                    Host::Exact(host) => HostPattern::Exact(host),
                    Host::Pattern(suffix) => HostPattern::Wildcard(suffix),
                };
                if !hosts.contains(&host) {
                    hosts.push(host);
                }
            }
            Err(why) => problem(format!("origin {entry:?} {why}; ignoring it")),
        }
    }
    (hosts, catch_all)
}

/// A `Host` value without its port, lowercased.
fn normalize_host(host: &str) -> Cow<'_, str> {
    let host = host.trim();
    let host = if let Some(rest) = host.strip_prefix('[') {
        // `[::1]:8080`
        rest.split(']').next().unwrap_or(rest)
    } else if let Some((name, port)) = host.split_once(':')
        && !port.contains(':')
    {
        name
    } else {
        host
    };
    let host = host.trim_end_matches('.');
    if host.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(host.to_ascii_lowercase())
    } else {
        Cow::Borrowed(host)
    }
}

/// A service's `base_url`, as the gateway dials it.
pub(crate) fn parse_base_url(url: &str) -> Option<ServiceTarget> {
    let (tls, rest) = match url.strip_prefix("https://") {
        Some(rest) => (true, rest),
        None => (false, url.strip_prefix("http://")?),
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let default_port = if tls { 443 } else { 80 };
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(port) => port.parse().ok()?,
            None if after.is_empty() => default_port,
            None => return None,
        };
        (host.to_string(), port)
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host.to_string(), port.parse().ok()?),
            None => (authority.to_string(), default_port),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some(ServiceTarget {
        tls,
        host,
        port,
        base_path: path.trim_end_matches('/').to_string(),
        local: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pb::service_discovery::Location;

    fn gateway(rid: &str, name: &str, origins: &[&str], routes: Vec<Route>) -> pb::Gateway {
        pb::Gateway {
            rid: rid.into(),
            encore_name: name.into(),
            origins: origins.iter().map(|h| h.to_string()).collect(),
            routes,
            ..Default::default()
        }
    }

    fn route(path: &str, service: &str) -> Route {
        Route {
            path: path.into(),
            methods: vec!["GET".into()],
            service: service.into(),
            service_path: String::new(),
        }
    }

    fn slice(gateways: Vec<pb::Gateway>, hosted: &[&str]) -> pb::RuntimeConfig {
        pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    gateways,
                    ..Default::default()
                }),
                credentials: None,
            }),
            deployment: Some(pb::Deployment {
                hosted_gateways: hosted.iter().map(|h| h.to_string()).collect(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn names(tables: &Tables, host: Option<&str>) -> Option<String> {
        tables.gateway_for(host).map(|g| g.name.clone())
    }

    #[test]
    fn hosts_match_exactly_then_by_pattern_then_the_catch_all() {
        let (tables, warnings) = Tables::build(&slice(
            vec![
                gateway("gw:api", "api", &["https://api.example.com"], vec![]),
                gateway(
                    "gw:tenants",
                    "tenants",
                    &["https://tenants.dev", "https://*.example.com"],
                    vec![],
                ),
                gateway(
                    "gw:deep",
                    "deep",
                    &["https://deep.dev", "http://*.eu.example.com:8080"],
                    vec![],
                ),
                gateway(
                    "gw:default",
                    "default",
                    &["https://default.dev", "*"],
                    vec![],
                ),
            ],
            &["gw:api", "gw:tenants", "gw:deep", "gw:default"],
        ));
        assert!(warnings.is_empty(), "{warnings:?}");

        assert_eq!(
            names(&tables, Some("api.example.com")).as_deref(),
            Some("api")
        );
        // Case and port do not matter: the edge routes by host.
        assert_eq!(
            names(&tables, Some("API.Example.com:8080")).as_deref(),
            Some("api")
        );
        assert_eq!(
            names(&tables, Some("acme.example.com")).as_deref(),
            Some("tenants")
        );
        // The most specific pattern wins.
        assert_eq!(
            names(&tables, Some("acme.eu.example.com")).as_deref(),
            Some("deep")
        );
        assert_eq!(
            names(&tables, Some("elsewhere.dev")).as_deref(),
            Some("default")
        );
        assert_eq!(names(&tables, None).as_deref(), Some("default"));
    }

    /// `cfg` with the gateways `elsewhere` lists in its service discovery,
    /// each at its own container, by its origins.
    fn with_remote(mut cfg: pb::RuntimeConfig, elsewhere: &[(&str, &[&str])]) -> pb::RuntimeConfig {
        let deployment = cfg.deployment.get_or_insert_with(Default::default);
        deployment.service_discovery = Some(pb::ServiceDiscovery {
            gateways: elsewhere
                .iter()
                .map(|(name, origins)| {
                    (
                        name.to_string(),
                        pb::service_discovery::GatewayLocation {
                            base_url: format!("http://{name}.internal:8080"),
                            auth_methods: vec![],
                            origins: origins.iter().map(|h| h.to_string()).collect(),

                            ..Default::default()
                        },
                    )
                })
                .collect(),
            ..Default::default()
        });
        cfg
    }

    fn picked(tables: &Tables, host: Option<&str>) -> Option<String> {
        match tables.pick(host)? {
            Picked::Hosted(i) => Some(format!("hosted {}", tables.gateways[i].name)),
            Picked::Remote(i) => Some(format!("remote {}", tables.remote_gateways[i].name)),
        }
    }

    #[test]
    fn a_gateway_served_elsewhere_is_picked_by_its_origins_after_the_hosted_ones() {
        let (tables, warnings) = Tables::build(&with_remote(
            slice(
                vec![
                    gateway("gw:api", "api", &["https://api.example.com"], vec![]),
                    gateway(
                        "gw:tenants",
                        "tenants",
                        &["https://tenants.dev", "https://*.example.com"],
                        vec![],
                    ),
                ],
                &["gw:api", "gw:tenants"],
            ),
            &[
                ("admin", &["https://admin.example.com"]),
                ("eu", &["https://eu.dev", "https://*.eu.example.com"]),
                (
                    "shadow",
                    &["https://api.example.com", "https://*.example.com"],
                ),
                ("fallback", &["https://fallback.dev", "*"]),
            ],
        ));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(tables.remote_gateways.len(), 4);

        assert_eq!(
            picked(&tables, Some("admin.example.com:8080")).as_deref(),
            Some("remote admin")
        );
        // A hosted gateway wins a host both name, exactly or by an equally
        // specific pattern.
        assert_eq!(
            picked(&tables, Some("api.example.com")).as_deref(),
            Some("hosted api")
        );
        assert_eq!(
            picked(&tables, Some("acme.example.com")).as_deref(),
            Some("hosted tenants")
        );
        // A more specific pattern elsewhere wins over a hosted one.
        assert_eq!(
            picked(&tables, Some("acme.eu.example.com")).as_deref(),
            Some("remote eu")
        );
        // No hosted catch-all: the one elsewhere.
        assert_eq!(
            picked(&tables, Some("elsewhere.dev")).as_deref(),
            Some("remote fallback")
        );
        assert_eq!(picked(&tables, None).as_deref(), Some("remote fallback"));
        // `gateway_for` names hosted gateways only.
        assert!(tables.gateway_for(Some("admin.example.com")).is_none());
    }

    #[test]
    fn a_lone_catch_all_serves_every_host_here_or_elsewhere() {
        let origins = &["https://api.dev", "*"];
        let (here, _) = Tables::build(&slice(
            vec![gateway("gw:api", "api", origins, vec![])],
            &["gw:api"],
        ));
        let (elsewhere, _) = Tables::build(&with_remote(slice(vec![], &[]), &[("api", origins)]));
        for host in [None, Some("api.dev"), Some("other.dev")] {
            assert_eq!(here.pick(host), Some(Picked::Hosted(0)));
            assert_eq!(elsewhere.pick(host), Some(Picked::Remote(0)));
        }
    }

    #[test]
    fn an_exact_match_elsewhere_beats_a_hosted_pattern_and_catch_all() {
        let (tables, _) = Tables::build(&with_remote(
            slice(
                vec![gateway(
                    "gw:api",
                    "api",
                    &["https://api.dev", "https://*.example.com", "*"],
                    vec![],
                )],
                &["gw:api"],
            ),
            &[("admin", &["https://admin.example.com"])],
        ));
        assert_eq!(
            tables.pick(Some(" ADMIN.Example.com.:443 ")),
            Some(Picked::Remote(0))
        );
        assert_eq!(
            tables.pick(Some("other.example.com")),
            Some(Picked::Hosted(0))
        );
    }

    #[test]
    fn normalizing_a_host_preserves_ipv6_addresses() {
        assert_eq!(normalize_host("[2001:DB8::1]:8080"), "2001:db8::1");
        assert_eq!(normalize_host("2001:db8::1"), "2001:db8::1");
    }

    #[test]
    fn a_hosted_catch_all_goes_before_one_elsewhere() {
        let (tables, _) = Tables::build(&with_remote(
            slice(
                vec![gateway("gw:api", "api", &["https://api.dev", "*"], vec![])],
                &["gw:api"],
            ),
            &[("fallback", &["https://fallback.dev", "*"])],
        ));
        assert_eq!(
            picked(&tables, Some("unknown.dev")).as_deref(),
            Some("hosted api")
        );
    }

    #[test]
    fn a_gateway_hosted_here_is_not_relayed_to() {
        let (tables, _) = Tables::build(&with_remote(
            slice(
                vec![gateway(
                    "gw:api",
                    "api",
                    &["https://api.example.com"],
                    vec![],
                )],
                &["gw:api"],
            ),
            &[("api", &["https://api.example.com"])],
        ));
        assert!(tables.remote_gateways.is_empty());
        assert_eq!(
            picked(&tables, Some("api.example.com")).as_deref(),
            Some("hosted api")
        );
    }

    #[test]
    fn a_gateway_program_relays_to_no_gateway() {
        let (tables, _) = Tables::for_program(&with_remote(
            slice(
                vec![gateway(
                    "gw:api",
                    "api",
                    &["https://api.example.com"],
                    vec![],
                )],
                &["gw:api"],
            ),
            &[("admin", &["https://admin.example.com"])],
        ));
        assert!(tables.remote_gateways.is_empty());
        assert_eq!(picked(&tables, Some("admin.example.com")), None);
    }

    #[test]
    fn a_gateway_elsewhere_at_an_unusable_address_is_warned_about_and_skipped() {
        let mut cfg = with_remote(
            slice(vec![], &[]),
            &[("admin", &["https://admin.example.com"])],
        );
        let discovery = cfg
            .deployment
            .as_mut()
            .and_then(|d| d.service_discovery.as_mut())
            .unwrap();
        discovery.gateways.get_mut("admin").unwrap().base_url = "ftp://admin".into();
        let (tables, warnings) = Tables::build(&cfg);
        assert!(tables.remote_gateways.is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("admin"), "{warnings:?}");
    }

    #[test]
    fn without_a_catch_all_an_unknown_host_matches_nothing() {
        let (tables, _) = Tables::build(&slice(
            vec![gateway(
                "gw:api",
                "api",
                &["https://api.example.com"],
                vec![],
            )],
            &["gw:api"],
        ));
        assert_eq!(names(&tables, Some("other.example.com")), None);
        assert_eq!(names(&tables, None), None);
    }

    #[test]
    fn several_catch_alls_are_warned_about() {
        let (tables, warnings) = Tables::build(&with_remote(
            slice(
                vec![gateway("gw:api", "api", &["https://api.dev", "*"], vec![])],
                &["gw:api"],
            ),
            &[("admin", &["https://admin.dev", "*"])],
        ));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("catch-all"), "{warnings:?}");
        assert_eq!(
            picked(&tables, Some("x.dev")).as_deref(),
            Some("hosted api")
        );
    }

    #[test]
    fn an_origin_that_is_no_origin_is_warned_about_and_ignored() {
        let (tables, warnings) = Tables::build(&slice(
            vec![gateway(
                "gw:api",
                "api",
                &["https://api.example.com", "admin.example.com"],
                vec![],
            )],
            &["gw:api"],
        ));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("gateway api: origin \"admin.example.com\" has no scheme"),
            "{warnings:?}"
        );
        assert_eq!(
            tables.gateways[0].hosts,
            [HostPattern::Exact("api.example.com".into())]
        );
    }

    /// `cfg` with `frontends`, each `(name, service, origins)`, and the
    /// services `here` and `elsewhere` in its service discovery, the first
    /// running in this container.
    fn with_frontends(
        mut cfg: pb::RuntimeConfig,
        frontends: &[(&str, &str, &[&str])],
        here: &[&str],
        elsewhere: &[&str],
    ) -> pb::RuntimeConfig {
        let resources = cfg.infra.as_mut().unwrap().resources.as_mut().unwrap();
        resources.frontends = frontends
            .iter()
            .map(|(name, service, origins)| pb::Frontend {
                rid: format!("fe:{name}"),
                encore_name: name.to_string(),
                service: service.to_string(),
                origins: origins.iter().map(|o| o.to_string()).collect(),
            })
            .collect();
        let deployment = cfg.deployment.get_or_insert_with(Default::default);
        deployment.hosted_services = here
            .iter()
            .map(|name| pb::HostedService {
                name: name.to_string(),
                ..Default::default()
            })
            .collect();
        let discovery = deployment
            .service_discovery
            .get_or_insert_with(Default::default);
        for (i, name) in here.iter().enumerate() {
            discovery.services.insert(
                name.to_string(),
                Location {
                    base_url: format!("http://127.0.0.1:{}", 9000 + i),
                    auth_methods: vec![],
                },
            );
        }
        for name in elsewhere {
            discovery.services.insert(
                name.to_string(),
                Location {
                    base_url: format!("http://{name}.internal:8080"),
                    auth_methods: vec![],
                },
            );
        }
        cfg
    }

    /// A frontend's origins are data, for its URL and for CORS, and pick
    /// nothing (ADR 0008): its host is a gateway's when a gateway lists it,
    /// and nothing's, or the catch-all's, when none does, whether its service
    /// runs here or elsewhere, and whether it is static.
    #[test]
    fn a_frontends_origins_pick_nothing() {
        let cfg = |catch_all: bool| {
            let mut api = vec!["https://api.example.com", "https://*.eu.example.com"];
            if catch_all {
                api.push("*");
            }
            with_frontends(
                with_remote(
                    slice(vec![gateway("gw:api", "api", &api, vec![])], &["gw:api"]),
                    &[("admin", &["https://admin.example.com"])],
                ),
                &[
                    // At the origins of the gateways that route its service,
                    // as a deployer lists one.
                    (
                        "web",
                        "web",
                        &["https://api.example.com", "https://*.eu.example.com"],
                    ),
                    ("shop", "shop", &["https://admin.example.com"]),
                    // At hosts of its own, which no gateway answers for.
                    ("cart", "cart", &["https://cart.example.com"]),
                    ("docs", "", &["https://docs.example.com"]),
                ],
                &["web", "cart"],
                &["shop"],
            )
        };
        let (tables, warnings) = Tables::build(&cfg(false));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            picked(&tables, Some("api.example.com")).as_deref(),
            Some("hosted api")
        );
        assert_eq!(
            picked(&tables, Some("www.eu.example.com")).as_deref(),
            Some("hosted api")
        );
        assert_eq!(
            picked(&tables, Some("admin.example.com")).as_deref(),
            Some("remote admin")
        );
        for host in ["cart.example.com", "docs.example.com"] {
            assert_eq!(picked(&tables, Some(host)), None, "{host}");
        }

        let (tables, _) = Tables::build(&cfg(true));
        for host in ["cart.example.com", "docs.example.com"] {
            assert_eq!(
                picked(&tables, Some(host)).as_deref(),
                Some("hosted api"),
                "{host}"
            );
        }
    }

    #[test]
    fn only_hosted_gateways_are_served_and_named_by_rid_or_name() {
        let (tables, warnings) = Tables::build(&slice(
            vec![
                gateway("gw:api", "api", &[], vec![route("/users/{id}", "users")]),
                gateway("gw:admin", "admin", &[], vec![]),
            ],
            // By encore name, as the local run names them; and an unknown one.
            &["api", "gw:ghost"],
        ));
        let served: Vec<_> = tables.gateways.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(served, ["api"]);
        assert_eq!(
            tables.gateways[0].router.route("GET", "/users/1"),
            Ok("users")
        );
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("gw:ghost"), "{warnings:?}");
    }

    #[test]
    fn route_conflicts_are_warned_about_not_fatal() {
        let (tables, warnings) = Tables::build(&slice(
            vec![gateway(
                "gw:api",
                "api",
                &[],
                vec![route("/things", "first"), route("/things", "second")],
            )],
            &["gw:api"],
        ));
        assert_eq!(tables.gateways.len(), 1);
        assert!(warnings[0].starts_with("gateway api:"), "{warnings:?}");
    }

    #[test]
    fn services_resolve_from_discovery_and_know_whether_they_are_local() {
        let mut cfg = slice(vec![], &[]);
        let deployment = cfg.deployment.as_mut().unwrap();
        deployment.hosted_services = vec![pb::HostedService {
            name: "users".into(),
            ..Default::default()
        }];
        let location = |url: &str| Location {
            base_url: url.into(),
            auth_methods: vec![],
        };
        deployment.service_discovery = Some(pb::ServiceDiscovery {
            services: [
                ("users".to_string(), location("http://127.0.0.1:9000")),
                (
                    "orders".to_string(),
                    location("https://orders.internal/api/"),
                ),
                ("broken".to_string(), location("orders.internal")),
            ]
            .into(),
            ..Default::default()
        });

        let (tables, warnings) = Tables::build(&cfg);
        assert_eq!(
            tables.services["users"],
            ServiceTarget {
                tls: false,
                host: "127.0.0.1".into(),
                port: 9000,
                base_path: String::new(),
                local: true,
            }
        );
        let orders = &tables.services["orders"];
        assert!(orders.tls && !orders.local);
        assert_eq!((orders.port, orders.base_path.as_str()), (443, "/api"));
        assert!(!tables.services.contains_key("broken"));
        assert!(warnings[0].contains("broken"), "{warnings:?}");
    }

    #[test]
    fn push_subscriptions_route_to_their_service_and_its_socket() {
        use pb::pub_sub_subscription::{GcpConfig, ProviderConfig};
        let mut cfg = slice(vec![], &[]);
        cfg.infra
            .as_mut()
            .unwrap()
            .resources
            .as_mut()
            .unwrap()
            .pubsub_clusters = vec![pb::PubSubCluster {
            subscriptions: vec![
                pb::PubSubSubscription {
                    rid: "sub:1".into(),
                    topic_encore_name: "signups".into(),
                    subscription_encore_name: "welcome".into(),
                    push_only: true,
                    service_name: "mailer".into(),
                    provider_config: Some(ProviderConfig::GcpConfig(GcpConfig {
                        push_service_account: Some("pusher@app.iam".into()),
                        push_jwt_audience: Some("https://app.example.com".into()),
                        ..Default::default()
                    })),
                    ..Default::default()
                },
                pb::PubSubSubscription {
                    rid: "sub:2".into(),
                    push_only: false,
                    service_name: "other".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        }];
        cfg.deployment.as_mut().unwrap().hosted_services = vec![
            pb::HostedService {
                name: "mailer".into(),
                push_socket: Some("/tmp/push/mailer.sock".into()),
                ..Default::default()
            },
            pb::HostedService {
                name: "other".into(),
                ..Default::default()
            },
            // A Worker of billing's, whose main process runs elsewhere.
            pb::HostedService {
                name: "billing".into(),
                worker: Some("sender".into()),
                push_socket: Some("/tmp/push/billing.sender.sock".into()),
                ..Default::default()
            },
        ];
        let (tables, _) = Tables::build(&cfg);
        assert_eq!(
            tables.push,
            HashMap::from([(
                "sub:1".into(),
                PushSubscription {
                    topic: "signups".into(),
                    name: "welcome".into(),
                    service: "mailer".into(),
                    worker: None,
                    service_account: Some("pusher@app.iam".into()),
                    audience: Some("https://app.example.com".into()),
                    ack_deadline: None,
                }
            )])
        );
        assert_eq!(
            tables.push_sockets,
            HashMap::from([
                ("mailer".into(), PathBuf::from("/tmp/push/mailer.sock")),
                (
                    "billing.sender".into(),
                    PathBuf::from("/tmp/push/billing.sender.sock")
                ),
            ])
        );
        // Billing's Worker runs here, its service does not.
        assert_eq!(
            tables.local,
            BTreeSet::from(["mailer".to_string(), "other".to_string()])
        );
    }

    #[test]
    fn calls_are_signed_with_each_services_first_method() {
        use pb::service_auth::{AuthMethod, EncoreAuth, NoopAuth};
        let keyed = pb::ServiceAuth {
            auth_method: Some(AuthMethod::EncoreAuth(EncoreAuth {
                auth_keys: vec![pb::EncoreAuthKey {
                    id: 1,
                    data: Some(pb::SecretData {
                        source: Some(pb::secret_data::Source::Embedded(b"k".to_vec())),
                        ..Default::default()
                    }),
                }],
            })),
        };
        let noop = pb::ServiceAuth {
            auth_method: Some(AuthMethod::Noop(NoopAuth {})),
        };
        let mut cfg = slice(vec![], &[]);
        let deployment = cfg.deployment.as_mut().unwrap();
        deployment.auth_methods = vec![keyed.clone(), noop.clone()];
        deployment.service_discovery = Some(pb::ServiceDiscovery {
            services: [
                (
                    "signed".to_string(),
                    Location {
                        base_url: "http://signed:8080".into(),
                        auth_methods: vec![keyed, noop],
                    },
                ),
                (
                    "unsigned".to_string(),
                    Location {
                        base_url: "http://unsigned:8080".into(),
                        auth_methods: vec![],
                    },
                ),
            ]
            .into(),
            ..Default::default()
        });
        let (tables, warnings) = Tables::build(&cfg);
        // Only that `noop` trusts unsigned calls, as the public does not
        // reach a container with no gateway.
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("trusted"), "{warnings:?}");
        assert_eq!(tables.signers["signed"].name(), "encore-auth");
        assert_eq!(tables.signers["unsigned"].name(), "noop");
        let inbound: Vec<_> = tables.inbound.iter().map(|m| m.name()).collect();
        assert_eq!(inbound, ["encore-auth", "noop"]);
    }

    #[test]
    fn the_public_reaches_a_container_with_a_gateway_here_or_elsewhere() {
        let takes = |cfg: &pb::RuntimeConfig| Tables::build(cfg).0.takes_public_requests;
        let with_service = |mut cfg: pb::RuntimeConfig| {
            let deployment = cfg.deployment.as_mut().unwrap();
            deployment.hosted_services = vec![pb::HostedService {
                name: "billing".into(),
                ..Default::default()
            }];
            deployment.service_discovery = Some(pb::ServiceDiscovery {
                services: [(
                    "billing".to_string(),
                    Location {
                        base_url: "http://127.0.0.1:8081".into(),
                        auth_methods: vec![],
                    },
                )]
                .into(),
                ..Default::default()
            });
            cfg
        };
        let with_frontend = |mut cfg: pb::RuntimeConfig, service: &str| {
            let resources = cfg.infra.as_mut().unwrap().resources.as_mut().unwrap();
            resources.frontends = vec![pb::Frontend {
                rid: "fe:shop".into(),
                encore_name: "shop".into(),
                service: service.into(),
                origins: vec!["https://shop.example.com".into()],
            }];
            cfg
        };

        assert!(!takes(&with_service(slice(vec![], &[]))));
        assert!(takes(&slice(
            vec![gateway(
                "gw:api",
                "api",
                &["https://api.example.com"],
                vec![]
            )],
            &["gw:api"],
        )));
        // A hosted gateway that cannot be served still has its requests
        // sent here.
        assert!(takes(&slice(vec![], &["gw:missing"])));

        let mut relaying = with_service(slice(vec![], &[]));
        let discovery = relaying.deployment.as_mut().unwrap();
        discovery.service_discovery.as_mut().unwrap().gateways = [(
            "admin".to_string(),
            pb::service_discovery::GatewayLocation {
                base_url: "http://admin:8080".into(),
                origins: vec!["https://admin.example.com".into()],
                ..Default::default()
            },
        )]
        .into();
        assert!(takes(&relaying));

        // A frontend brings no public requests, its service's here or not:
        // they reach its service through a gateway (ADR 0008).
        for service in ["billing", "orders", ""] {
            assert!(
                !takes(&with_frontend(with_service(slice(vec![], &[])), service)),
                "{service:?}"
            );
        }
    }

    #[test]
    fn base_urls_parse_to_what_is_dialed() {
        let target = |url| parse_base_url(url).map(|t| (t.tls, t.host, t.port, t.base_path));
        assert_eq!(
            target("http://127.0.0.1:8081/users"),
            Some((false, "127.0.0.1".into(), 8081, "/users".into()))
        );
        assert_eq!(
            target("https://[::1]:8443"),
            Some((true, "::1".into(), 8443, String::new()))
        );
        assert_eq!(target("ftp://x"), None);
        assert_eq!(target("http://:80"), None);
        assert_eq!(
            parse_base_url("http://[::1]:80").unwrap().authority(),
            "[::1]:80"
        );
    }
}
