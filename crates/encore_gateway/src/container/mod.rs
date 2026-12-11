//! The edge every container runs, in its supervisor (build ADR 0007),
//! configured from its runtime-config slice.
//!
//! It has two endpoints:
//!
//! - The **external listener** (`ENCORE_LISTEN_ADDR`, `0.0.0.0:$PORT`) is the
//!   one way into the container. A request without `x-encore-service` is
//!   public: its host (`x-forwarded-host`, else `Host`) picks one of the
//!   gateways this container hosts, whose CORS policy and route table decide
//!   what it reaches, or one service discovery says another container
//!   serves, which it is relayed to (ADR 0004). A request with the header is
//!   a call from another container, addressed to a service directly, and is
//!   accepted or refused by the deployment's auth methods; one with
//!   `x-encore-gateway` is a public request another container relayed here,
//!   accepted or refused the same way.
//!   A request with `x-encore-auth` is from the platform, and is accepted or
//!   refused by the platform's keys. Pub/Sub push requests and
//!   `/__encore/healthz` are answered here too: a push for a service here is
//!   verified, and its message handed to the service's process over its push
//!   socket ([`push`]).
//! - The **egress endpoint** (`ENCORE_EGRESS_LISTEN_ADDR`, loopback only) is
//!   where this container's services send their calls to other services,
//!   addressed by `x-encore-service` or by the first path segment, as through
//!   the local run's proxy.
//!
//! Either way the target service is looked up in the slice's service
//! discovery: a service in this container is dialled on its loopback address,
//! and any other at its `base_url` — another container's external listener,
//! which it reaches naming the service in `x-encore-service`.
//!
//! The gateway signs and verifies calls between containers on its services'
//! behalf, which hold no keys ([`auth`]): every request it sends to another
//! container is signed with the target's method, and every call arriving from
//! one is verified with the deployment's. A verified call is for a service in
//! this container, and is never relayed on. A request from the platform is
//! not a call: one for a service elsewhere is relayed to its container as it
//! came, its signature verified there too.
//!
//! A hosted gateway may have code: then its **gateway program** serves it,
//! with its Middleware, and the external listener is the program's
//! **front** ([`ContainerGateway::with_program`], build ADR 0007). It picks
//! the gateway by host as for any other, and passes each of its requests on
//! to the program's unix socket as it came, keeping its protocol and `Host`,
//! with the client's address in [`CLIENT_IP_HEADER`](crate::CLIENT_IP_HEADER),
//! which it removes from every request a client sends. CORS, routing,
//! Middleware and the edge span are the program's. While the program cannot
//! be reached, its requests are answered 503 and the other gateways'
//! served. Healthz, pushes, calls from other containers and requests from the
//! platform stay the front's.
//!
//! Each endpoint is a hop: it records the span of every request it takes, and
//! a client span for each attempt to send it on ([`crate::edge`]). The
//! external listener records the edge span of every public request, under
//! its gateway's name, and makes its trace's head-sampling decision; a
//! request it hands to a service here that it did not take as an entry
//! gateway (a call from another container, once it is the app's, a public request
//! another container's gateway sent on, a request from the platform) has its
//! span under that service's name, as a call egress hands to a service here
//! does. Egress records nothing of a call to another container, whose
//! external listener does. Pub/Sub pushes have none: a message carries its
//! publisher's trace in its attributes.
//!
//! A **gateway program** in a container serves its gateway on the same
//! gateway, built from its own slice ([`ContainerGateway::for_program`]),
//! with its Middleware and without an egress endpoint: its code calls
//! through the edge's. It holds no keys, and has the supervisor's signing
//! service sign the requests it forwards to other containers and verify the
//! calls they send it (ADR 0002). It listens where its supervisor says
//! ([`ProgramListener`]): on the external port, which it then serves as the
//! edge would there, or behind the front, on a unix socket, taking its
//! gateway's public requests from the front alone ([`behind_front`]).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use encore_runtimecfg::pb;
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

use crate::GatewayError;
use crate::edge::EdgeTracer;
use crate::middleware::{Chain, CompleteQueue, MiddlewareSpec};
use auth::Signing;
use behind_front::FrontSocket;

mod auth;
pub(crate) mod behind_front;
mod egress;
mod external;
pub(crate) mod forward;
mod health;
mod push;
mod relay_ids;
pub mod tables;

pub use health::{WORKER_MIN_UPTIME, WorkerHealth};
pub use tables::{Serving, Tables};

/// How long a stopping gateway waits for the requests in flight. With
/// [`FLUSH_BUDGET`](crate::edge::FLUSH_BUDGET), under the supervisor's 10s
/// stop timeout for the gateway, so the gateway exits on its own rather than
/// being killed.
pub const IN_FLIGHT_BUDGET: Duration = Duration::from_secs(8);

/// A container's gateway.
pub struct ContainerGateway {
    tables: Arc<Tables>,
    identity: health::Identity,
    draining: Arc<AtomicBool>,
    workers: WorkerHealth,
    /// The check of the container's egress, timed from when the gateway was
    /// built, if the config asks for one. Serving runs it.
    egress: Option<health::EgressCheck>,
    /// The requests both endpoints are serving.
    in_flight: TaskTracker,
    edge: EdgeTracer,
    push: Arc<encore_pubsub_push::Pusher>,
    signing: Arc<Signing>,
    /// The relays it sends, and those it has served from other containers.
    relay_ids: Arc<relay_ids::RelayIds>,
}

/// Where a gateway program takes its gateway's requests (build ADR 0007).
pub(crate) enum ProgramListener {
    /// The container's external port: the program is its one gateway, and
    /// serves there what the edge would.
    Port(std::net::TcpListener),
    /// A unix socket behind the supervisor's front, which passes it its
    /// gateway's public requests and nothing else.
    BehindFront(FrontSocket),
}

/// Where the external listener listens.
enum ExternalAt {
    /// A TCP address, by what pingora listens on, and the socket it takes
    /// there if one is handed over.
    Tcp(String, Option<crate::HandedOver>),
    /// A gateway program's socket behind the front.
    BehindFront(FrontSocket),
}

impl ContainerGateway {
    /// Builds the gateway from its runtime-config slice. Returns it with
    /// warnings about configuration it could not use. Its edge spans are
    /// recorded nowhere until [`Self::with_telemetry`].
    pub fn new(cfg: &pb::RuntimeConfig) -> (Self, Vec<String>) {
        let (tables, warnings) = Tables::build(cfg);
        (ContainerGateway::with(cfg, tables, Signing::Keys), warnings)
    }

    /// Builds a gateway program's gateway from its slice
    /// (`encore_runtimecfg::slice::for_gateway_program`), which holds no
    /// keys: `signing`, the supervisor's signing service, signs and verifies
    /// for it. Its own service, the first the slice hosts, is the program:
    /// healthz probes the others only. Returns it with warnings, as
    /// [`Self::new`] does.
    pub(crate) fn for_program(
        cfg: &pb::RuntimeConfig,
        signing: encore_call_signing::SigningClient,
    ) -> (Self, Vec<String>) {
        let (tables, warnings) = Tables::for_program(cfg);
        let gateway = ContainerGateway::with(cfg, tables, Signing::Service(Box::new(signing)));
        (gateway, warnings)
    }

    fn with(cfg: &pb::RuntimeConfig, tables: Tables, signing: Signing) -> Self {
        ContainerGateway {
            tables: Arc::new(tables),
            identity: health::Identity::from_config(cfg),
            draining: Arc::new(AtomicBool::new(false)),
            workers: WorkerHealth::default(),
            egress: health::EgressCheck::from_config(cfg),
            in_flight: TaskTracker::new(),
            edge: EdgeTracer::noop(),
            push: Arc::new(encore_pubsub_push::Pusher::new()),
            signing: Arc::new(signing),
            relay_ids: Arc::new(relay_ids::RelayIds::new()),
        }
    }

    /// Records edge spans with `edge`. Stopping flushes it.
    pub fn with_telemetry(mut self, edge: EdgeTracer) -> Self {
        self.edge = edge;
        self
    }

    /// Runs `specs`, in order, on the public requests the hosted gateway
    /// named `gateway` routes, calling their `complete` hooks from `queue`.
    /// Returns the gateway with warnings about matches naming what that
    /// gateway does not serve.
    ///
    /// Only public, routed requests reach Middleware: calls from other
    /// containers, pushes, healthz, preflights and route misses are the
    /// gateway's alone, and a public request relayed to another container
    /// reaches that container as a verified call, so its Middleware runs
    /// once, here.
    pub fn with_middleware(
        mut self,
        gateway: &str,
        specs: Vec<MiddlewareSpec>,
        queue: CompleteQueue,
    ) -> Result<(Self, Vec<String>), GatewayError> {
        // The tables are shared only once serving, which consumes the
        // gateway.
        let tables = Arc::get_mut(&mut self.tables)
            .expect("a container gateway's tables are not shared before it serves");
        let Some(hosted) = tables.gateways.iter_mut().find(|g| g.name == gateway) else {
            return Err(GatewayError::UnknownGateway(gateway.to_string()));
        };
        let (chain, warnings) = Chain::compile(specs, &hosted.routes, queue).map_err(|source| {
            GatewayError::Middleware {
                gateway: gateway.to_string(),
                source,
            }
        })?;
        hosted.middleware = chain;
        Ok((self, warnings))
    }

    /// Has the program of the hosted gateway named `gateway` serve its public
    /// requests, on the unix socket at `socket` (build ADR 0007): this
    /// gateway is then its program's front, passing each of its requests on
    /// as it came, with no CORS, routing, Middleware or edge span of its own,
    /// and answering 503 while the program cannot be reached.
    pub fn with_program(
        self,
        gateway: &str,
        socket: impl Into<PathBuf>,
    ) -> Result<Self, GatewayError> {
        self.served_by(gateway, Serving::Program(socket.into()))
    }

    /// Answers the public requests of the hosted gateway named `gateway`,
    /// a gateway with code whose program does not run in this container,
    /// with 503, rather than serving them past its Middleware.
    pub fn with_missing_program(self, gateway: &str) -> Result<Self, GatewayError> {
        self.served_by(gateway, Serving::MissingProgram)
    }

    fn served_by(mut self, gateway: &str, serving: Serving) -> Result<Self, GatewayError> {
        // The tables are shared only once serving, which consumes the
        // gateway.
        let tables = Arc::get_mut(&mut self.tables)
            .expect("a container gateway's tables are not shared before it serves");
        let Some(hosted) = tables.gateways.iter_mut().find(|g| g.name == gateway) else {
            return Err(GatewayError::UnknownGateway(gateway.to_string()));
        };
        hosted.serving = serving;
        Ok(self)
    }

    /// Takes pushes with `pusher`, rather than one verifying with Google's
    /// keys.
    #[cfg(test)]
    pub(crate) fn with_pusher(mut self, pusher: encore_pubsub_push::Pusher) -> Self {
        self.push = Arc::new(pusher);
        self
    }

    /// The names of the gateways this container serves the public for.
    pub fn hosted_gateways(&self) -> Vec<String> {
        self.tables
            .gateways
            .iter()
            .map(|g| g.name.clone())
            .collect()
    }

    /// A handle that starts draining: healthz reports unavailable, so load
    /// balancers stop sending traffic, while requests are still served.
    pub fn drain_handle(&self) -> DrainHandle {
        DrainHandle(Arc::clone(&self.draining))
    }

    /// Checks the container's Workers by `workers`, which the supervisor
    /// reports their processes to: healthz reports unavailable until each has
    /// kept running a while.
    pub fn with_workers(mut self, workers: WorkerHealth) -> Self {
        self.workers = workers;
        self
    }

    /// Serves the external listener on `external`, and the egress endpoint on
    /// `egress` if given, until `shutdown` is set.
    ///
    /// Then it stops taking connections, waits for the requests in flight,
    /// for up to [`IN_FLIGHT_BUDGET`], calls the Middleware `complete` hooks
    /// still queued and exports the edge spans it holds, each for up to
    /// [`FLUSH_BUDGET`](crate::edge::FLUSH_BUDGET), before returning.
    pub async fn serve(
        self,
        external: SocketAddr,
        egress: Option<SocketAddr>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), GatewayError> {
        let external = Some(ExternalAt::Tcp(external.to_string(), None));
        let egress = egress.map(|addr| (addr.to_string(), None));
        self.serve_at(external, egress, shutdown).await
    }

    /// Like [`serve`](Self::serve), on listeners the caller has bound
    /// already, and with no external listener when `external` is `None`.
    ///
    /// For the supervisor, which binds the container's ports before it
    /// starts the processes that rely on them being taken, and which leaves
    /// the external port to a gateway program that owns it (build ADR 0007).
    pub async fn serve_listeners(
        self,
        external: Option<std::net::TcpListener>,
        egress: Option<std::net::TcpListener>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), GatewayError> {
        let hand_over = |listener: Option<std::net::TcpListener>| {
            listener
                .map(|l| crate::hand_over(l).map_err(GatewayError::Listener))
                .transpose()
        };
        let (external, egress) = match (hand_over(external), hand_over(egress)) {
            (Ok(external), Ok(egress)) => (external, egress),
            (Err(err), _) | (_, Err(err)) => return Err(err),
        };
        let external = external.map(|(addr, fds)| ExternalAt::Tcp(addr, fds));
        self.serve_at(external, egress, shutdown).await
    }

    /// Serves a gateway program's gateway on `listener` until `shutdown` is
    /// set, with no egress endpoint, then stops as [`serve`](Self::serve)
    /// does.
    pub(crate) async fn serve_program(
        self,
        listener: ProgramListener,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), GatewayError> {
        let external = match listener {
            ProgramListener::Port(listener) => {
                let (addr, fds) = crate::hand_over(listener).map_err(GatewayError::Listener)?;
                ExternalAt::Tcp(addr, fds)
            }
            ProgramListener::BehindFront(socket) => ExternalAt::BehindFront(socket),
        };
        self.serve_at(Some(external), None, shutdown).await
    }

    /// Serves each listener given — the egress endpoint by the address
    /// pingora listens on and the socket it takes there, if one is handed
    /// over — then stops as [`serve`](Self::serve) does.
    async fn serve_at(
        self,
        external: Option<ExternalAt>,
        egress: Option<(String, Option<crate::HandedOver>)>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), GatewayError> {
        // Only healthz answers on the external listener reads the check, so
        // it runs only with one.
        if external.is_some()
            && let Some(egress) = self.egress.clone()
        {
            tokio::spawn(egress.run());
        }
        let external = external.map(|at| {
            let app = |behind_front| external::External {
                tables: Arc::clone(&self.tables),
                identity: self.identity,
                draining: Arc::clone(&self.draining),
                workers: self.workers.clone(),
                egress: self.egress.clone(),
                in_flight: self.in_flight.clone(),
                edge: self.edge.clone(),
                push: Arc::clone(&self.push),
                signing: Arc::clone(&self.signing),
                relay_ids: Arc::clone(&self.relay_ids),
                behind_front,
            };
            let shutdown = shutdown.clone();
            async move {
                match at {
                    ExternalAt::Tcp(addr, fds) => {
                        crate::serve_app_at(app(false), addr, fds, shutdown).await
                    }
                    ExternalAt::BehindFront(socket) => socket.serve(app(true), shutdown).await,
                }
            }
        });
        let egress = egress.map(|(addr, fds)| {
            let app = egress::Egress {
                tables: Arc::clone(&self.tables),
                in_flight: self.in_flight.clone(),
                edge: self.edge.clone(),
            };
            crate::serve_app_at(app, addr, fds, shutdown.clone())
        });
        let served = match (external, egress) {
            (Some(external), Some(egress)) => {
                let (a, b) = tokio::join!(external, egress);
                a.and(b)
            }
            (Some(external), None) => external.await,
            (None, Some(egress)) => egress.await,
            (None, None) => Ok(()),
        };

        // The listeners are closed, and the connections they accepted are
        // still being served.
        self.in_flight.close();
        if !self.in_flight.is_empty() {
            tracing::info!(
                requests = self.in_flight.len(),
                "waiting for the requests in flight"
            );
        }
        if tokio::time::timeout(IN_FLIGHT_BUDGET, self.in_flight.wait())
            .await
            .is_err()
        {
            tracing::warn!(
                requests = self.in_flight.len(),
                "stopping with requests still in flight"
            );
        }
        let chains = self.tables.gateways.iter().map(|g| g.middleware.clone());
        crate::middleware::hosted::finish(chains.collect()).await;
        self.edge.shutdown().await;
        served
    }
}

/// Starts a gateway's drain. See [`ContainerGateway::drain_handle`].
#[derive(Clone)]
pub struct DrainHandle(Arc<AtomicBool>);

impl DrainHandle {
    pub fn start(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_draining(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests;
