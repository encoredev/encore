//! Serving a Gateway Program: the process of a service that hosts a gateway
//! (parser ADR 0008), serving that one gateway on the Gateway Core with the
//! service's Middleware (ADR 0001).
//!
//! A language binding of the SDK core calls [`serve`] — or [`Program::bind`]
//! then [`Program::serve`], to know when the program is listening — with the
//! process's runtime-config slice, the [`ProgramEnv`] its supervisor gave it,
//! and the Middleware the program registered.
//!
//! # Which gateway
//!
//! The slice's `deployment.hosted_gateways` names exactly one gateway: the
//! service's own, named after it. Its `Gateway` resource gives the routes it
//! exposes and its CORS policy, as for a stock gateway.
//!
//! # The process contract
//!
//! - [`LISTEN_ENV`] says where the program serves its gateway:
//!   `tcp:<host:port>`, or `unix:<path>` when the supervisor's Front passes
//!   it the requests ([`BEHIND_FRONT_ENV`]).
//! - [`SIGNING_SOCKET_ENV`], in a container, is the supervisor's Signing
//!   Service, which signs the program's calls to other containers: the
//!   program never holds the signing keys (ADR 0002).
//!
//! # Modes
//!
//! **Local** (`encore run`): every service URL in the slice's service
//! discovery points at the daemon's runtime proxy, `http://<proxy>/<service>`,
//! as the stock local gateways forward to it. The program forwards each
//! routed request to the proxy, naming its service in `x-encore-service`, and
//! listens on TCP. It logs no line per request, which the run feed would
//! show beside the request's own entry.
//!
//! **Container**, wherever its supervisor names a Signing Service: the
//! program is the container gateway serving its one gateway
//! ([`ContainerGateway::for_program`]), with its Middleware and no egress
//! endpoint. Its gateway dials the services it forwards to itself, by the
//! slice's `gateway_program`: those beside it on loopback, the
//! others at their base URLs, with signatures from the Signing Service; its
//! code calls services through the supervisor's egress endpoint, which signs
//! them, as a service's does. It listens on the container's external port,
//! as the container's one gateway, serving there what the edge would —
//! healthz, Pub/Sub pushes, and calls from other containers, which the
//! Signing Service verifies — or on a Unix socket behind the Front, taking
//! its gateway's public requests from the Front alone.
//!
//! # Stopping
//!
//! A program stops when its `shutdown` is set ([`Program::serve`]). One that
//! owns the external port is the container's way in, and drains first, as
//! the container's gateway process did: its supervisor's first SIGTERM
//! starts the drain ([`Program::drain_handle`]), in which healthz answers
//! 503 while requests are still served, and the second stops it, or the
//! drain budget does ([`drain_budget`]). Behind the Front, the Front drains,
//! and locally there is nothing to drain: those stop at the first.

use std::fmt;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::str::FromStr;

use encore_call_signing::SigningClient;
use encore_runtimecfg::pb;
use tokio::sync::watch;

use crate::container::behind_front::{Front, FrontSocket};
use crate::container::tables::parse_base_url;
use crate::container::{ContainerGateway, DrainHandle, ProgramListener};
use crate::edge::{EdgeConfig, EdgeTracer};
use crate::middleware::{CompleteQueue, MiddlewareSpec};
use crate::{CsrfPolicy, Gateway, GatewayError, MetaHeaders, PathPolicy, Upstream};

/// Where the program serves its gateway: `tcp:<host:port>` or
/// `unix:<path>`. Required.
pub const LISTEN_ENV: &str = "ENCORE_GATEWAY_LISTEN";

/// The path of the supervisor's Signing Service socket, which signs the
/// program's calls to services in other containers and verifies calls from
/// them (ADR 0002). Set only in a container.
pub const SIGNING_SOCKET_ENV: &str = "ENCORE_SIGNING_SOCKET";

/// `1` when the supervisor's Front passes the program its gateway's
/// requests, rather than the program owning the external port: the client
/// address and host it sets are then trusted, from that peer only.
pub const BEHIND_FRONT_ENV: &str = "ENCORE_GATEWAY_BEHIND_FRONT";

/// How long a stopping program waits for the requests in flight before it
/// calls the `complete` hooks still queued: the container gateway's budget.
pub const IN_FLIGHT_BUDGET: std::time::Duration = crate::container::IN_FLIGHT_BUDGET;

/// How long Kubernetes waits after SIGTERM before it kills the container, in
/// seconds: what a program owning the external port drains for at most. Its
/// supervisor gives it to that program alone.
pub const K8S_GRACE_ENV: &str = "ENCORE_K8S_GRACE_TERMINATION_SECONDS";

/// What a program owning the external port drains for at most without
/// [`K8S_GRACE_ENV`].
pub const DEFAULT_DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// Where a program serves its gateway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listen {
    Tcp(SocketAddr),
    /// A Unix socket, which the supervisor's Front connects to.
    Unix(PathBuf),
}

impl FromStr for Listen {
    type Err = ProgramError;

    /// `tcp:<host:port>`, the host an address or a name resolving to one, or
    /// `unix:<path>`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || ProgramError::InvalidListen(s.to_string());
        if let Some(path) = s.strip_prefix("unix:") {
            if path.is_empty() {
                return Err(invalid());
            }
            return Ok(Listen::Unix(PathBuf::from(path)));
        }
        let addr = s.strip_prefix("tcp:").ok_or_else(invalid)?;
        if let Ok(addr) = addr.parse() {
            return Ok(Listen::Tcp(addr));
        }
        // `localhost:8080`: a name, resolved once, now.
        addr.to_socket_addrs()
            .ok()
            .and_then(|mut addrs| addrs.next())
            .map(Listen::Tcp)
            .ok_or_else(invalid)
    }
}

impl fmt::Display for Listen {
    /// As [`LISTEN_ENV`] names it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Listen::Tcp(addr) => write!(f, "tcp:{addr}"),
            Listen::Unix(path) => write!(f, "unix:{}", path.display()),
        }
    }
}

/// What a program's supervisor tells it through its environment: see the
/// module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramEnv {
    pub listen: Listen,
    /// The Signing Service's socket, in a container.
    pub signing_socket: Option<PathBuf>,
    /// Whether the supervisor's Front passes the program its requests.
    pub behind_front: bool,
}

impl ProgramEnv {
    /// Reads the process's environment.
    pub fn from_env() -> Result<Self, ProgramError> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Reads an environment by `get`, which returns a variable's value, if
    /// it is set. An empty value is unset.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, ProgramError> {
        let get = |key| get(key).filter(|v| !v.is_empty());
        let listen = get(LISTEN_ENV).ok_or(ProgramError::NoListen)?.parse()?;
        let behind_front = match get(BEHIND_FRONT_ENV).as_deref() {
            None | Some("0") => false,
            Some("1") => true,
            Some(other) => return Err(ProgramError::InvalidBehindFront(other.to_string())),
        };
        Ok(ProgramEnv {
            listen,
            signing_socket: get(SIGNING_SOCKET_ENV).map(PathBuf::from),
            behind_front,
        })
    }
}

/// Errors returned when starting a gateway program.
#[derive(Debug, thiserror::Error)]
pub enum ProgramError {
    #[error("{LISTEN_ENV} is not set; gateway programs must be started by Encore")]
    NoListen,
    #[error("invalid {LISTEN_ENV} value {0:?}: expected tcp:<host:port> or unix:<path>")]
    InvalidListen(String),
    #[error("invalid {BEHIND_FRONT_ENV} value {0:?}: expected 1 or 0")]
    InvalidBehindFront(String),
    /// The slice hosts no gateway: the service declares none.
    #[error(
        "this process does not host a gateway: the service's encore.service.json has no \
         \"gateway\" section"
    )]
    NoGateway,
    #[error("this process hosts multiple gateways ({0}); a gateway program can serve only one")]
    SeveralGateways(String),
    #[error("hosted gateway {0:?} was not found in the runtime config")]
    UnknownGateway(String),
    #[error("runtime config service discovery lists no services to forward requests to")]
    NoServices,
    #[error("service {service:?} has an invalid base URL {url:?}")]
    InvalidServiceUrl { service: String, url: String },
    /// In a container, where a program serves on a Unix socket or behind
    /// the Front, its supervisor signs its calls between containers.
    #[error(
        "{SIGNING_SOCKET_ENV} is not set; container gateway programs require the supervisor's \
         signing service"
    )]
    NoSigningService,
    /// Behind the Front a program listens on a Unix socket, and only there.
    #[error(
        "incompatible {LISTEN_ENV} ({listen}) and {BEHIND_FRONT_ENV} ({front}): behind the front, \
         a gateway program must listen on a Unix socket"
    )]
    FrontListen { listen: Listen, front: &'static str },
    /// Locally, every service is behind the runtime proxy.
    #[error(
        "services {first:?} and {other:?} do not share a single local runtime proxy; in a \
         container, set {SIGNING_SOCKET_ENV} to the signing service socket"
    )]
    SeveralProxies { first: String, other: String },
    #[error("no active Tokio runtime to serve gateway on: {0}")]
    NoRuntime(String),
    #[error("failed to bind gateway listener on {listen}: {source}")]
    Bind {
        listen: Listen,
        #[source]
        source: std::io::Error,
    },
}

/// A program's gateway, listening and not yet serving.
pub struct Program {
    name: String,
    /// Where it listens, with the port the system chose for port 0.
    listen: Listen,
    serving: Serving,
}

/// How a program serves, by its mode.
enum Serving {
    /// Locally: the gateway, forwarding to the runtime proxy, with the
    /// edge telemetry it flushes once stopped.
    Local {
        gateway: Box<Gateway>,
        listener: std::net::TcpListener,
        edge: EdgeTracer,
    },
    /// In a container: the container gateway, which flushes its own.
    Container {
        gateway: Box<ContainerGateway>,
        listener: ProgramListener,
    },
}

impl Program {
    /// Builds the gateway `cfg` hosts with `specs`, in order, as its
    /// Middleware, and binds the address `env` names, from within a Tokio
    /// runtime, on which the gateway's edge telemetry and `complete` hooks
    /// run. Warnings about the configuration — a route conflict, a match
    /// naming what the gateway does not serve — are logged.
    ///
    /// Once it returns, the program is listening: connections wait for
    /// [`Self::serve`].
    pub fn bind(
        cfg: &pb::RuntimeConfig,
        env: &ProgramEnv,
        specs: Vec<MiddlewareSpec>,
    ) -> Result<Self, GatewayError> {
        Self::bind_behind(cfg, env, specs, Front::Ancestor)
    }

    /// [`bind`](Self::bind), trusting `front` as the Front, behind it.
    fn bind_behind(
        cfg: &pb::RuntimeConfig,
        env: &ProgramEnv,
        specs: Vec<MiddlewareSpec>,
        front: Front,
    ) -> Result<Self, GatewayError> {
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|err| ProgramError::NoRuntime(err.to_string()))?;
        match (&env.listen, env.behind_front) {
            (Listen::Unix(_), true) | (Listen::Tcp(_), false) => {}
            (listen, behind_front) => {
                return Err(ProgramError::FrontListen {
                    listen: listen.clone(),
                    front: if behind_front { "sets" } else { "does not set" },
                }
                .into());
            }
        }
        let resource = hosted_gateway(cfg)?;
        let in_container = env.signing_socket.is_some() || env.behind_front;
        if in_container {
            Self::bind_container(cfg, env, specs, &resource, front, &handle)
        } else {
            Self::bind_local(cfg, env, specs, &resource, &handle)
        }
    }

    /// Locally: the gateway, forwarding every request to the runtime proxy.
    fn bind_local(
        cfg: &pb::RuntimeConfig,
        env: &ProgramEnv,
        specs: Vec<MiddlewareSpec>,
        resource: &pb::Gateway,
        handle: &tokio::runtime::Handle,
    ) -> Result<Self, GatewayError> {
        let Listen::Tcp(addr) = env.listen else {
            unreachable!("checked: not behind the Front, a program listens on TCP");
        };
        let upstream = local_upstream(cfg)?;
        let (gateway, conflicts) = Gateway::new(
            resource.encore_name.clone(),
            resource.cors.as_ref(),
            MetaHeaders::none(),
            &resource.routes,
            upstream,
        )?;
        let csrf = CsrfPolicy::from_proto(resource.csrf.as_ref()).map_err(|source| {
            GatewayError::Csrf {
                gateway: resource.encore_name.clone(),
                source,
            }
        })?;
        let gateway = gateway
            .with_paths(PathPolicy::from_proto(resource.paths.as_ref()))
            .with_csrf(csrf);
        let queue = CompleteQueue::start(handle, CompleteQueue::DEFAULT_CAPACITY);
        let (gateway, warnings) = gateway.with_middleware(specs, queue)?;
        for warning in conflicts.iter().chain(&warnings) {
            tracing::warn!(gateway = %resource.encore_name, "{warning}");
        }
        let mut edge_config = EdgeConfig::from_runtime_config(cfg);
        edge_config.resource.service_name = resource.encore_name.clone();
        let edge = edge_config.start(handle);
        // The run feed shows each request from its trace, as it does the
        // daemon's own gateways'.
        let gateway = gateway.with_telemetry(edge.clone()).without_access_log();

        let (listener, addr) = bind_tcp(addr)?;
        Ok(Program {
            name: resource.encore_name.clone(),
            listen: Listen::Tcp(addr),
            serving: Serving::Local {
                gateway: Box::new(gateway),
                listener,
                edge,
            },
        })
    }

    /// In a container: the container gateway, serving the one gateway, its
    /// calls signed and verified by the Signing Service.
    fn bind_container(
        cfg: &pb::RuntimeConfig,
        env: &ProgramEnv,
        specs: Vec<MiddlewareSpec>,
        resource: &pb::Gateway,
        front: Front,
        handle: &tokio::runtime::Handle,
    ) -> Result<Self, GatewayError> {
        let signing = env
            .signing_socket
            .as_ref()
            .ok_or(ProgramError::NoSigningService)?;
        let name = resource.encore_name.clone();
        let (gateway, warnings) = ContainerGateway::for_program(cfg, SigningClient::new(signing));
        let queue = CompleteQueue::start(handle, CompleteQueue::DEFAULT_CAPACITY);
        let (gateway, conflicts) = gateway.with_middleware(&name, specs, queue)?;
        for warning in warnings.iter().chain(&conflicts) {
            tracing::warn!(gateway = %name, "{warning}");
        }
        let mut edge_config = EdgeConfig::from_runtime_config(cfg);
        edge_config.resource.service_name = resource.encore_name.clone();
        let edge = edge_config.start(handle);
        let gateway = gateway.with_telemetry(edge);

        let (listener, listen) = match &env.listen {
            Listen::Tcp(addr) => {
                let (listener, addr) = bind_tcp(*addr)?;
                (ProgramListener::Port(listener), Listen::Tcp(addr))
            }
            Listen::Unix(path) => {
                let socket =
                    FrontSocket::bind(path, front).map_err(|source| ProgramError::Bind {
                        listen: env.listen.clone(),
                        source,
                    })?;
                (ProgramListener::BehindFront(socket), env.listen.clone())
            }
        };
        Ok(Program {
            name,
            listen,
            serving: Serving::Container {
                gateway: Box::new(gateway),
                listener,
            },
        })
    }

    /// The gateway's name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Where it listens: where [`ProgramEnv::listen`] says, with the port
    /// the system chose for port 0.
    pub fn listen(&self) -> &Listen {
        &self.listen
    }

    /// Starts the gateway's drain, in which healthz answers 503 while
    /// requests are still served, for a program that owns the container's
    /// external port; `None` for one that does not, which has nothing to
    /// drain: behind the Front, or locally.
    pub fn drain_handle(&self) -> Option<DrainHandle> {
        match &self.serving {
            Serving::Container {
                gateway,
                listener: ProgramListener::Port(_),
            } => Some(gateway.drain_handle()),
            _ => None,
        }
    }

    /// In a container, takes pushes with `pusher`, rather than one verifying
    /// with Google's keys.
    #[cfg(test)]
    fn with_pusher(mut self, pusher: encore_pubsub_push::Pusher) -> Self {
        if let Serving::Container { gateway, listener } = self.serving {
            let gateway = Box::new(gateway.with_pusher(pusher));
            self.serving = Serving::Container { gateway, listener };
        }
        self
    }

    /// Serves the gateway until `shutdown` is set to `true`. Then it stops
    /// taking connections, waits for the requests in flight, for up to
    /// [`IN_FLIGHT_BUDGET`], calls the `complete` hooks still queued, and
    /// exports the edge spans it holds, before returning.
    pub async fn serve(self, shutdown: watch::Receiver<bool>) -> Result<(), GatewayError> {
        match self.serving {
            Serving::Local {
                gateway,
                listener,
                edge,
            } => {
                let served = gateway
                    .serve_listener_draining(listener, shutdown, IN_FLIGHT_BUDGET)
                    .await;
                edge.shutdown().await;
                served
            }
            Serving::Container { gateway, listener } => {
                gateway.serve_program(listener, shutdown).await
            }
        }
    }
}

/// How long a program owning the external port drains for at most, if
/// nothing stops it before: [`K8S_GRACE_ENV`], else
/// [`DEFAULT_DRAIN_BUDGET`].
pub fn drain_budget() -> std::time::Duration {
    drain_budget_of(std::env::var(K8S_GRACE_ENV).ok().as_deref())
}

/// The drain budget for a [`K8S_GRACE_ENV`] of `grace`.
fn drain_budget_of(grace: Option<&str>) -> std::time::Duration {
    grace
        .and_then(|secs| secs.parse::<u64>().ok())
        .map(std::time::Duration::from_secs)
        .unwrap_or(DEFAULT_DRAIN_BUDGET)
}

/// A TCP listener at `addr`, and the address it took.
fn bind_tcp(addr: SocketAddr) -> Result<(std::net::TcpListener, SocketAddr), ProgramError> {
    let bind_err = |source| ProgramError::Bind {
        listen: Listen::Tcp(addr),
        source,
    };
    let listener = std::net::TcpListener::bind(addr).map_err(bind_err)?;
    let addr = listener.local_addr().map_err(bind_err)?;
    Ok((listener, addr))
}

/// Serves the gateway `cfg` hosts, where `env` says, with `specs` as its
/// Middleware, until `shutdown` is set to `true`: [`Program::bind`], then
/// [`Program::serve`].
pub async fn serve(
    cfg: &pb::RuntimeConfig,
    env: ProgramEnv,
    specs: Vec<MiddlewareSpec>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), GatewayError> {
    Program::bind(cfg, &env, specs)?.serve(shutdown).await
}

/// The one gateway `cfg` hosts, by rid or, as the local run names them, by
/// its Encore name.
fn hosted_gateway(cfg: &pb::RuntimeConfig) -> Result<pb::Gateway, ProgramError> {
    let hosted = cfg
        .deployment
        .as_ref()
        .map(|d| d.hosted_gateways.as_slice())
        .unwrap_or_default();
    let name = match hosted {
        [] => return Err(ProgramError::NoGateway),
        [name] => name,
        several => return Err(ProgramError::SeveralGateways(several.join(", "))),
    };
    let gateways = cfg
        .infra
        .as_ref()
        .and_then(|i| i.resources.as_ref())
        .map(|r| r.gateways.as_slice())
        .unwrap_or_default();
    gateways
        .iter()
        .find(|g| &g.rid == name)
        .or_else(|| gateways.iter().find(|g| &g.encore_name == name))
        .cloned()
        .ok_or_else(|| ProgramError::UnknownGateway(name.clone()))
}

/// The runtime proxy every service URL points at, in a local run: where the
/// gateway forwards, as in a container, by its own service discovery when
/// the slice has one.
fn local_upstream(cfg: &pb::RuntimeConfig) -> Result<Upstream, ProgramError> {
    let mut services: Vec<_> = cfg
        .deployment
        .as_ref()
        .and_then(|d| {
            d.gateway_program
                .as_ref()
                .and_then(|p| p.service_discovery.as_ref())
                .or(d.service_discovery.as_ref())
        })
        .map(|d| d.services.iter().collect())
        .unwrap_or_default();
    services.sort_by(|a, b| a.0.cmp(b.0));

    let mut origin: Option<(String, (bool, String, u16))> = None;
    for (service, location) in services {
        let target =
            parse_base_url(&location.base_url).ok_or_else(|| ProgramError::InvalidServiceUrl {
                service: service.clone(),
                url: location.base_url.clone(),
            })?;
        let this = (target.tls, target.host, target.port);
        match &origin {
            None => origin = Some((service.clone(), this)),
            Some((first, seen)) if *seen != this => {
                return Err(ProgramError::SeveralProxies {
                    first: first.clone(),
                    other: service.clone(),
                });
            }
            Some(_) => {}
        }
    }
    let Some((service, (tls, host, port))) = origin else {
        return Err(ProgramError::NoServices);
    };
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
        .ok_or_else(|| ProgramError::InvalidServiceUrl {
            service,
            url: format!("{host}:{port}"),
        })?;
    Ok(Upstream {
        addr,
        host: Some(host),
        tls,
    })
}

#[cfg(test)]
mod tests;
