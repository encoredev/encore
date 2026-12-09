//! The Encore API gateway.
//!
//! [`Gateway`] is the edge a client actually talks to: it terminates the listen
//! address, enforces the gateway's **CORS policy**, resolves which service
//! serves the request, and forwards it. It is built on [`pingora`], like the
//! production gateway in `runtimes/core`, and the CORS semantics started as
//! that gateway's, copied into [`cors`] (see that module for how they have
//! since changed).
//!
//! An inbound request names only its own path — `GET /users/123`. The
//! gateway's [`Router`] says that belongs to `users`, and the request is
//! forwarded with `x-encore-service: users` so the upstream needn't re-derive
//! it. A request matching no route on this gateway is rejected here; the table
//! holds only the endpoints exposed on *this* gateway, which is what makes
//! gateway exposure real rather than decorative.
//!
//! Because the target is a header the gateway sets, any `x-encore-service` a
//! *client* sends is discarded — honouring it would let anyone reach a service
//! the gateway does not expose, which would make exposure meaningless.
//!
//! It does not do service *discovery*. In a local run the upstream is
//! `encore_runtime_proxy`, which turns the service name into a live process
//! (starting it on demand) and owns the request feed; the gateway sits in front
//! of it so that each gateway is its own origin — which is what makes
//! per-gateway CORS meaningful, since one service may be exposed on two
//! gateways under different policies.
//!
//! It is an entry gateway ([`edge`]): it records the edge span of every
//! request it routes or rejects, under its name, and makes the head-sampling
//! decision for its trace, with a client span for each attempt to send a
//! request upstream. The proxy behind it hosts the services and is the hop
//! handing each request to its service, so the edge span of a request it
//! routes records neither headers nor bodies; one it answers itself records
//! its headers. A preflight it allows is not recorded. Each request its CORS
//! policy refuses records why ([`cors`]). Each response to a request it
//! records names the trace in [`edge::TRACE_ID_HEADER`]. What it forwards
//! names the host and the client it came from in `x-forwarded-host` and
//! `x-forwarded-for`, which the proxy's span records. With the propagation
//! check on, it gives what it forwards the propagation mark
//! ([`edge::EdgeTracer::mark`]).
//!
//! Configuration comes from the runtime config's gateway message
//! ([`encore_runtimecfg::pb::Gateway`]), so the daemon hands over the same
//! value it puts in the app's runtime config, with no mapping in between.
//!
//! [`container`] is the other shape: the edge of every container image,
//! configured from its runtime-config slice, which routes to services itself
//! rather than through a proxy. The container supervisor links it in (build
//! ADR 0007); the `encore-gateway` binary serves it as a process of its own.
//!
//! [`program`] is the third: a Gateway Program, the process of a service
//! hosting a gateway, serving it with the service's own Middleware through a
//! language binding of the SDK core.
//!
//! [`edge`] is the edge span a gateway records for each external request,
//! with the head-sampling decision for its trace.
//!
//! `grpc_web` bridges a browser's gRPC-Web call of a gRPC API to gRPC, at
//! whichever gateway the browser reaches (ADR 0011).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use encore_runtime_proxy::SERVICE_HEADER;
use encore_runtimecfg::pb;
use encore_telemetry::opentelemetry::Context;
use http::header;
use pingora::apps::HttpServerOptions;
use pingora::http::ResponseHeader;
use pingora::protocols::ALPN;
use pingora::protocols::http::error_resp;
use pingora::proxy::{FailToProxy, ProxyHttp, Session, http_proxy_service};
use pingora::server::configuration::{Opt, ServerConf};
use pingora::upstreams::peer::HttpPeer;
use pingora::{ErrorSource, ErrorType};
use tokio::sync::watch;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::container::forward::respond_error;
use crate::edge::{Capture, EdgeSpan, EdgeTracer, rejection};
use crate::middleware::hosted::{Arrival, Hosted};
use crate::middleware::{Chain, CompleteQueue, MiddlewareSpec};

pub mod container;
pub mod cors;
pub mod csrf;
pub mod edge;
mod grpc_web;
pub mod middleware;
pub mod program;
pub mod request_path;
pub use encore_runtimecfg::redact;
pub mod router;
mod websocket;

/// Before the gateway writes an answer of its own: keeps the client's
/// connection for its next request only when nothing of this one's body is
/// left unread, as with a `GET`. An answer written before a body is read
/// leaves the rest of the body where the next request would be read from, so
/// that connection is closed after the answer.
///
/// A client the gateway refuses over and over, as a rate limit does, then
/// keeps its connection rather than opening one per request.
pub(crate) fn close_if_body_unread(session: &mut Session) {
    if !session.is_body_done() {
        session.set_keepalive(None);
    }
}

pub use cors::cors_headers_config::CorsHeadersConfig;
pub use csrf::CsrfPolicy;
pub use request_path::{PathAction, PathPolicy};

/// What serves `method` at `path` in `router`: its route, or, with `cors`
/// off, for a preflight no route answers, the service serving the path, as
/// it is then the service's to answer (gateway ADR 0006).
pub(crate) fn route<'r>(
    router: &'r Router,
    cors: &CorsHeadersConfig,
    method: &str,
    path: &str,
) -> Result<router::Routed<'r>, RouteMiss> {
    match cors.is_on() {
        true => router.resolve(method, path),
        false => router.resolve_options_too(method, path),
    }
}
pub use cors::MetaHeaders;
pub use router::{EndpointRoutes, Matched, Route, RouteMiss, Router, ServiceRoute};

/// Errors returned when building or serving a gateway.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    /// The runtime config's CORS settings could not be converted into a policy
    /// (for example, an `extra_allowed_headers` entry is not a valid header name).
    #[error("invalid CORS configuration for gateway {gateway}: {source}")]
    Cors {
        gateway: String,
        #[source]
        source: anyhow::Error,
    },
    /// The runtime config's CSRF settings are not usable: an origin not
    /// spelled as a browser sends it, or a pattern that is no path.
    #[error("invalid CSRF configuration for gateway {gateway}: {source}")]
    Csrf {
        gateway: String,
        #[source]
        source: anyhow::Error,
    },
    /// Pingora rejected the server configuration.
    #[error("invalid pingora server configuration: {0}")]
    Config(String),
    /// Failed to adopt the listener passed to [`Gateway::serve_listener`].
    #[error("failed to adopt gateway listener: {0}")]
    Listener(#[source] std::io::Error),
    /// Middleware registration failed for the gateway.
    #[error("failed to register middleware for gateway {gateway}: {source}")]
    Middleware {
        gateway: String,
        #[source]
        source: middleware::Error,
    },
    /// Middleware was provided for a gateway that this container does not serve.
    #[error("gateway {0:?} is not served by this process")]
    UnknownGateway(String),
    /// The gateway program could not start with its current runtime config and
    /// environment.
    #[error(transparent)]
    Program(#[from] program::ProgramError),
}

/// Where the gateway forwards the requests it accepts.
#[derive(Clone, Debug)]
pub struct Upstream {
    /// The socket address to dial.
    pub addr: SocketAddr,
    /// The value to use for the `Host` header / TLS SNI. Defaults to the
    /// address when `None`.
    pub host: Option<String>,
    /// Whether to connect over TLS.
    pub tls: bool,
}

/// An API gateway: a CORS-enforcing edge in front of one upstream.
pub struct Gateway {
    name: String,
    cors: CorsHeadersConfig,
    paths: PathPolicy,
    csrf: CsrfPolicy,
    /// The routes `router` is built from, which its Middleware is compiled
    /// against.
    routes: Vec<Route>,
    router: Router,
    upstream: Upstream,
    edge: EdgeTracer,
    middleware: Chain,
    /// The requests being served, so a gateway program can wait for them
    /// when it stops.
    in_flight: TaskTracker,
    /// Whether each request is logged once served.
    access_log: bool,
}

impl Gateway {
    /// Builds a gateway named `name` from its runtime CORS config, forwarding
    /// to `upstream`.
    ///
    /// `meta` carries the headers the gateway must allow or expose because its
    /// endpoints' schemas use them; pass [`MetaHeaders::none`] when the caller
    /// has no schema view (a local run's proxy does not inspect endpoints).
    ///
    /// A `cors` of `None` means the runtime config declared no CORS settings,
    /// which yields the same policy as an all-default `Cors` message: any
    /// origin without credentials, answered `*`, and none with them. Callers
    /// that want the permissive local-development behaviour must say so
    /// explicitly in the config they pass. One whose `disabled` is set
    /// handles no CORS at all (gateway ADR 0006).
    ///
    /// Its edge spans are recorded nowhere until [`Self::with_telemetry`].
    pub fn new(
        name: impl Into<String>,
        cors_cfg: Option<&pb::gateway::Cors>,
        meta: MetaHeaders,
        routes: &[Route],
        upstream: Upstream,
    ) -> Result<(Self, Vec<String>), GatewayError> {
        let name = name.into();
        let default = pb::gateway::Cors::default();
        let cors = cors::config(cors_cfg.unwrap_or(&default), meta).map_err(|source| {
            GatewayError::Cors {
                gateway: name.clone(),
                source,
            }
        })?;
        let (router, conflicts) = Router::build(routes);
        Ok((
            Self {
                name,
                cors,
                paths: PathPolicy::default(),
                csrf: CsrfPolicy::default(),
                routes: routes.to_vec(),
                router,
                upstream,
                edge: EdgeTracer::noop(),
                middleware: Chain::none(),
                in_flight: TaskTracker::new(),
                access_log: true,
            },
            conflicts,
        ))
    }

    /// Records edge spans with `edge`.
    pub fn with_telemetry(mut self, edge: EdgeTracer) -> Self {
        self.edge = edge;
        self
    }

    /// Applies `paths` when validating and normalizing public request paths
    /// (ADR 0009). Defaults to [`PathPolicy::default`] (`reject` for both).
    pub fn with_paths(mut self, paths: PathPolicy) -> Self {
        self.paths = paths;
        self
    }

    /// Refuses the unsafe requests a page of another origin sends as `csrf`
    /// says (ADR 0010). Defaults to [`CsrfPolicy::default`]: on, trusting
    /// only what its CORS policy allows.
    pub fn with_csrf(mut self, csrf: CsrfPolicy) -> Self {
        self.csrf = csrf;
        self
    }

    /// Logs no line per request served: for a gateway whose log would only
    /// repeat what is shown of each request already — a gateway program's in
    /// a local run, whose output the run feed shows, beside each request's
    /// own entry from its trace. The daemon's own gateways log to the
    /// daemon's log, not the feed.
    pub fn without_access_log(mut self) -> Self {
        self.access_log = false;
        self
    }

    /// Runs `specs`, in order, on the requests the gateway routes, calling
    /// their `complete` hooks from `queue`. Returns the gateway with warnings
    /// about matches naming what it does not serve.
    pub fn with_middleware(
        mut self,
        specs: Vec<MiddlewareSpec>,
        queue: CompleteQueue,
    ) -> Result<(Self, Vec<String>), GatewayError> {
        let (chain, warnings) = Chain::compile(specs, &self.routes, queue).map_err(|source| {
            GatewayError::Middleware {
                gateway: self.name.clone(),
                source,
            }
        })?;
        self.middleware = chain;
        Ok((self, warnings))
    }

    /// What serves `method` at `path`: its route, or for a preflight with the
    /// gateway's CORS off, the service serving the path.
    fn route(&self, method: &str, path: &str) -> Result<router::Routed<'_>, RouteMiss> {
        route(&self.router, &self.cors, method, path)
    }

    /// Starts the request's edge span, routed to `matched` when known: with
    /// its exchange when the gateway answers it, without when it goes on to
    /// the proxy, which records it.
    fn start_edge(&self, session: &Session, ctx: &mut GatewayCtx, matched: Option<Matched<'_>>) {
        // A retry calls `upstream_peer` again: the request keeps its span.
        if ctx.edge.is_some() {
            return;
        }
        let service_path = ctx.service_path.as_deref();
        let client = session
            .client_addr()
            .and_then(|a| a.as_inet())
            .map(|a| a.ip());
        let received = ctx.received.unwrap_or_else(std::time::SystemTime::now);
        ctx.edge = Some(self.edge.start(
            session.req_header(),
            client,
            received,
            matched.map(|m| m.route),
            Some(&self.name),
            matched.map(|m| m.service),
            match matched {
                Some(_) => Capture::Nothing,
                None => Capture::Exchange,
            },
            service_path,
        ));
    }

    /// How many distinct paths this gateway serves.
    pub fn route_count(&self) -> usize {
        self.router.len()
    }

    /// The gateway's Encore name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Serves the gateway on `listen_addr` until `shutdown` is set to `true`.
    ///
    /// Like the runtime proxy, the listener speaks HTTP/1.1 and cleartext
    /// HTTP/2 on the one port, and each hop keeps the protocol the client
    /// chose — a gRPC call is HTTP/2 end to end, and an HTTP/1.1 hop anywhere
    /// in between would break its streams and `grpc-status` trailer.
    pub async fn serve(
        self,
        listen_addr: SocketAddr,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), GatewayError> {
        let middleware = self.middleware.clone();
        let served = serve_app(self, listen_addr, shutdown).await;
        middleware::hosted::finish(vec![middleware]).await;
        served
    }

    /// Like [`serve`](Self::serve), on a socket the caller has bound already.
    ///
    /// For a caller that has to know the address before the gateway is up —
    /// to tell others where it will be — and that picked the port by binding
    /// `:0`. Handing over the socket it bound, rather than its address for
    /// the gateway to bind again, leaves no moment in which something else
    /// can take the port. (On Windows, which pingora cannot hand a socket to,
    /// the moment remains: the socket is released and its address bound
    /// again.)
    pub async fn serve_listener(
        self,
        listener: std::net::TcpListener,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), GatewayError> {
        let (addr, fds) = hand_over(listener).map_err(GatewayError::Listener)?;
        let middleware = self.middleware.clone();
        let served = serve_app_at(self, addr, fds, shutdown).await;
        middleware::hosted::finish(vec![middleware]).await;
        served
    }

    /// Like [`serve_listener`](Self::serve_listener), and once stopped,
    /// waits up to `budget` for the requests in flight before the
    /// `complete` hooks still queued are called: what a gateway program
    /// does, whose Middleware must hear of every request it served.
    pub(crate) async fn serve_listener_draining(
        self,
        listener: std::net::TcpListener,
        shutdown: watch::Receiver<bool>,
        budget: Duration,
    ) -> Result<(), GatewayError> {
        let (addr, fds) = hand_over(listener).map_err(GatewayError::Listener)?;
        let middleware = self.middleware.clone();
        let in_flight = self.in_flight.clone();
        let served = serve_app_at(self, addr, fds, shutdown).await;
        // The listener is closed; the connections it accepted are still
        // being served.
        in_flight.close();
        if tokio::time::timeout(budget, in_flight.wait())
            .await
            .is_err()
        {
            tracing::warn!(
                requests = in_flight.len(),
                "stopping with requests still in flight"
            );
        }
        middleware::hosted::finish(vec![middleware]).await;
        served
    }
}

/// The table pingora takes an already-bound socket from, by the address it is
/// told to listen on: the one it otherwise hands a listener over in during a
/// graceful upgrade.
#[cfg(unix)]
type HandedOver = pingora::server::ListenFds;
#[cfg(not(unix))]
type HandedOver = ();

/// Puts `listener` where pingora will take it from, returning the address to
/// tell pingora to listen on.
#[cfg(unix)]
fn hand_over(listener: std::net::TcpListener) -> std::io::Result<(String, Option<HandedOver>)> {
    use std::os::fd::IntoRawFd;
    let addr = listener.local_addr()?.to_string();
    // Pingora's runtime takes it as it would a socket of its own: one that
    // does not block.
    listener.set_nonblocking(true)?;
    let mut fds = pingora::server::Fds::new();
    // Pingora owns it from here, and closes it when it is done.
    fds.add(addr.clone(), listener.into_raw_fd());
    Ok((addr, Some(Arc::new(fds.into()))))
}

#[cfg(not(unix))]
fn hand_over(listener: std::net::TcpListener) -> std::io::Result<(String, Option<HandedOver>)> {
    Ok((listener.local_addr()?.to_string(), None))
}

/// Serves `app` on `listen_addr` until `shutdown` is set to `true`, speaking
/// HTTP/1.1 and cleartext HTTP/2 on the one port.
pub(crate) async fn serve_app<SV>(
    app: SV,
    listen_addr: SocketAddr,
    shutdown: watch::Receiver<bool>,
) -> Result<(), GatewayError>
where
    SV: ProxyHttp + Send + Sync + 'static,
    <SV as ProxyHttp>::CTX: Send + Sync,
{
    serve_app_at(app, listen_addr.to_string(), None, shutdown).await
}

/// [`serve_app`], on the address `listen_addr` names, taking the socket from
/// `fds` if it is there.
async fn serve_app_at<SV>(
    app: SV,
    listen_addr: String,
    #[cfg_attr(not(unix), allow(unused_variables))] fds: Option<HandedOver>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), GatewayError>
where
    SV: ProxyHttp + Send + Sync + 'static,
    <SV as ProxyHttp>::CTX: Send + Sync,
{
    let conf = server_conf()?;
    let mut proxy = http_proxy_service(&conf, app);
    if let Some(logic) = proxy.app_logic_mut() {
        logic.server_options = Some(server_options());
    }
    proxy.add_tcp(&listen_addr);

    use pingora::services::Service as _;
    proxy
        .start_service(
            #[cfg(unix)]
            fds,
            shutdown,
            1, // listeners_per_fd
        )
        .await;

    Ok(())
}

/// Pingora's default server configuration, which every listener runs with.
pub(crate) fn server_conf() -> Result<Arc<ServerConf>, GatewayError> {
    let conf = ServerConf::new_with_opt_override(&Opt {
        upgrade: false,
        daemon: false,
        nocapture: false,
        test: false,
        conf: None,
    })
    .ok_or_else(|| GatewayError::Config("could not build default server config".to_string()))?;
    Ok(Arc::new(conf))
}

/// How every listener speaks: HTTP/1.1, and cleartext HTTP/2 on the same
/// socket.
pub(crate) fn server_options() -> HttpServerOptions {
    // `HttpServerOptions` is `#[non_exhaustive]`, so a default is the only
    // way in.
    #[allow(clippy::field_reassign_with_default)]
    let options = {
        let mut options = HttpServerOptions::default();
        options.h2c = true;
        options
    };
    options
}

/// One served request, as the container gateway logs it.
pub(crate) struct RequestLog<'a> {
    /// `external` or `egress`.
    pub listener: &'static str,
    /// `public`, `internal`, `push` or `unrouted`.
    pub kind: &'static str,
    pub gateway: Option<&'a str>,
    pub method: &'a str,
    pub path: &'a str,
    pub service: Option<&'a str>,
    /// 0 when nothing was written back.
    pub status: u16,
    pub duration_ms: u64,
    pub correlation_id: Option<&'a str>,
    pub error: Option<&'a str>,
}

/// One structured line per request, at a level that says how it went.
pub(crate) fn log_request(log: RequestLog<'_>) {
    macro_rules! emit {
        ($level:ident) => {
            tracing::$level!(
                listener = log.listener,
                kind = log.kind,
                gateway = log.gateway,
                encore.gateway.name = log.gateway,
                method = %log.method,
                path = %log.path,
                service = log.service,
                encore.target.service.name = log.service,
                status = log.status,
                duration_ms = log.duration_ms,
                correlation_id = log.correlation_id,
                error = log.error,
                "request completed"
            )
        };
    }
    match log.status {
        0 => emit!(error),
        s if s >= 500 => emit!(error),
        s if s >= 400 => emit!(warn),
        _ => emit!(info),
    }
}

/// Spells the request's method in upper case, as the router matches it.
///
/// HTTP methods are case-sensitive, but the router is not: `get` reaches a
/// `GET` route. Without this, Middleware would match the method as the
/// client spelled it — a policy scoped to `GET` would not see `get` — and the
/// service would be sent a method other than the one the gateway routed and
/// checked. One spelling, from here on, for all three.
pub(crate) fn normalize_method(req: &mut pingora::http::RequestHeader) {
    let method = req.method.as_str();
    if method.bytes().any(|b| b.is_ascii_lowercase())
        && let Ok(upper) = http::Method::from_bytes(method.to_ascii_uppercase().as_bytes())
    {
        req.set_method(upper);
    }
}

/// The header prefix of the call metadata a service writes and trusts: the
/// caller, the user, and Request Context.
const META_PREFIX: &str = "x-encore-meta-";

/// Removes every call-metadata header: a public client may not claim to be
/// a caller, or set Request Context.
pub(crate) fn strip_meta(upstream: &mut pingora::http::RequestHeader) {
    let names: Vec<String> = upstream
        .headers
        .keys()
        .map(|k| k.as_str())
        .filter(|k| k.starts_with(META_PREFIX))
        .map(str::to_string)
        .collect();
    for name in names {
        upstream.remove_header(&name);
    }
}

/// Removes the headers the platform describes a cron job's run with: only
/// a request verified as the platform's may say it is one, or name the run
/// a job's endpoint takes as its idempotency key.
pub(crate) fn strip_cron(upstream: &mut pingora::http::RequestHeader) {
    let names: Vec<String> = upstream
        .headers
        .keys()
        .map(|k| k.as_str())
        .filter(|k| encore_reqauth::platform::is_cron_header(k))
        .map(str::to_string)
        .collect();
    for name in names {
        upstream.remove_header(&name);
    }
}

/// Removes every `x-encore-` header spelled with `_` for `-`, which an app
/// served through WSGI reads as the header Encore sends
/// ([`encore_reqauth::is_underscored_encore_header`]): a client's
/// `x_encore_meta_ctx_user` would otherwise reach it as Request Context the
/// gateway set. Encore never sends one, so none is kept, from anyone.
pub(crate) fn strip_underscored(upstream: &mut pingora::http::RequestHeader) {
    let names: Vec<String> = upstream
        .headers
        .keys()
        .map(|k| k.as_str())
        .filter(|k| encore_reqauth::is_underscored_encore_header(k))
        .map(str::to_string)
        .collect();
    for name in names {
        upstream.remove_header(&name);
    }
}

/// The header the container's front sets on every request it passes to a
/// gateway program: the address of the client it accepted the request from,
/// where the program sees only the front's socket (build ADR 0007). The
/// front owns it: a copy a client sends is removed from every request the
/// external listener takes, and the program trusts it only from a peer that
/// is its supervisor (ADR 0002).
pub const CLIENT_IP_HEADER: &str = "x-encore-client-ip";

/// The header carrying a caller-supplied correlation id, logged so a gateway
/// request can be tied to whatever the caller was doing. The name and the
/// 64-character clamp match the Go runtime's `ExtCorrelationID`, so one id
/// travels through both.
const CORRELATION_ID_HEADER: &str = "x-correlation-id";

/// The longest correlation id logged. The value is caller-supplied, and a log
/// line is not the place to find out how long a client is willing to make one.
const CORRELATION_ID_MAX: usize = 64;

/// Sends `upstream` to `path`, its query string kept: where a rewriting
/// route sends a request on its service.
pub(crate) fn rewrite_path(
    upstream: &mut pingora::http::RequestHeader,
    path: &str,
) -> pingora::Result<()> {
    let target = match upstream.uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    let uri: http::Uri = target
        .parse()
        .map_err(|e| pingora::Error::because(ErrorType::InternalError, "rewriting the path", e))?;
    upstream.set_uri(uri);
    Ok(())
}

/// Replaces the path of `req` with `path`, keeping its scheme, authority, and
/// query string. Used when a gateway's [`PathPolicy`] normalizes a request's
/// path before routing, Middleware, and forwarding (ADR 0009).
pub(crate) fn set_request_path(
    req: &mut pingora::http::RequestHeader,
    path: &str,
) -> pingora::Result<()> {
    let target = match req.uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_string(),
    };
    let pq: http::uri::PathAndQuery = target
        .parse()
        .map_err(|e| pingora::Error::because(ErrorType::InternalError, "rewriting the path", e))?;
    let mut parts = req.uri.clone().into_parts();
    parts.path_and_query = Some(pq);
    let uri = http::Uri::from_parts(parts)
        .map_err(|e| pingora::Error::because(ErrorType::InternalError, "rewriting the path", e))?;
    req.set_uri(uri);
    Ok(())
}

/// Per-request gateway state.
#[derive(Default)]
pub struct GatewayCtx {
    /// The service the router resolved, set on the upstream request so the
    /// proxy behind us doesn't re-derive it from the path.
    service: Option<String>,
    /// Where on the service the request goes, when its route rewrites it.
    service_path: Option<String>,
    /// What the request was, captured before it is forwarded: by the time the
    /// request is logged the upstream may have rewritten the header.
    method: String,
    path: String,
    /// The caller's `X-Correlation-ID`, if it sent one.
    correlation_id: Option<String>,
    /// When the gateway took the request, for the served duration.
    start: Option<std::time::Instant>,
    /// When the request arrived, which its edge span starts at.
    received: Option<std::time::SystemTime>,
    edge: Option<EdgeSpan>,
    /// The request's Middleware.
    middleware: Hosted,
    /// The request's place in [`Gateway::in_flight`], given up when it is
    /// done.
    _in_flight: Option<TaskTrackerToken>,
}

impl GatewayCtx {
    /// The edge span's context, for the log lines about the request.
    fn log_context(&self) -> Option<Context> {
        self.edge.as_ref().map(EdgeSpan::context)
    }
}

#[async_trait]
impl ProxyHttp for Gateway {
    type CTX = GatewayCtx;

    fn new_ctx(&self) -> Self::CTX {
        GatewayCtx {
            _in_flight: Some(self.in_flight.token()),
            ..GatewayCtx::default()
        }
    }

    fn init_downstream_modules(&self, modules: &mut pingora::modules::http::HttpModules) {
        grpc_web::modules(modules);
    }

    async fn early_request_filter(
        &self,
        session: &mut Session,
        _ctx: &mut Self::CTX,
    ) -> pingora::Result<()>
    where
        Self::CTX: Send + Sync,
    {
        grpc_web::enable(session);
        Ok(())
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<bool>
    where
        Self::CTX: Send + Sync,
    {
        // Record here rather than in `upstream_peer`, so the requests that
        // never reach an upstream — preflights, and anything the router
        // rejects — are logged too. Those are the ones worth seeing.
        normalize_method(session.req_header_mut());
        {
            let header = session.req_header();
            ctx.start = Some(std::time::Instant::now());
            ctx.received = Some(std::time::SystemTime::now());
            ctx.method = header.method.as_str().to_string();
            ctx.path = header
                .uri
                .path_and_query()
                .map_or("/", |pq| pq.path())
                .to_string();
            ctx.correlation_id = header
                .headers
                .get(CORRELATION_ID_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.chars().take(CORRELATION_ID_MAX).collect());
        }
        tracing::debug!(
            gateway = %self.name,
            method = %ctx.method,
            path = %ctx.path,
            correlation_id = ctx.correlation_id.as_deref(),
            "starting request"
        );

        if let Err(detail) = websocket::unpack_headers(session.req_header_mut()) {
            session.set_keepalive(None);
            self.start_edge(session, ctx, None);
            if let Some(edge) = ctx.edge.as_mut() {
                edge.reject(rejection::INVALID_REQUEST);
            }
            respond_error(
                session,
                ctx.edge.as_ref(),
                400,
                "invalid_argument",
                detail,
                |_, _| Ok(()),
            )
            .await?;
            return Ok(true);
        }

        // A preflight is answered by the gateway itself: it asks what the
        // *gateway* permits, so forwarding it upstream would both waste a hop
        // and let the upstream's own answer override the policy. With the
        // gateway's CORS off it is the service's to answer, and routed as
        // any request (gateway ADR 0006).
        //
        // One the policy allows is not recorded.
        if session.req_header().method == http::Method::OPTIONS && self.cors.is_on() {
            let mut resp = ResponseHeader::build(200, None)?;
            let applied = self.cors.set_headers(session.req_header(), &mut resp);
            if applied.is_err() {
                self.start_edge(session, ctx, None);
            } else if !cors::allowed(session.req_header(), &resp) {
                self.start_edge(session, ctx, None);
                if let Some(edge) = ctx.edge.as_mut() {
                    edge.reject(rejection::CORS_REJECTED);
                }
            }
            cors::explain(session.req_header(), &resp, &applied?, ctx.edge.as_ref());
            resp.insert_header(header::CONTENT_LENGTH, 0)?;
            if let Some(edge) = &ctx.edge {
                edge.name_trace(&mut resp)?;
            }
            session.write_response_header(Box::new(resp), true).await?;
            return Ok(true);
        }

        // Refused or normalized per the gateway's path policy so services read
        // the same path its routes and Middleware match (ADR 0009).
        match request_path::prepare(session.req_header().uri.path(), self.paths) {
            Ok(std::borrow::Cow::Borrowed(_)) => {}
            Ok(std::borrow::Cow::Owned(normalized)) => {
                set_request_path(session.req_header_mut(), &normalized)?;
                ctx.path = normalized;
            }
            Err(why) => {
                self.start_edge(session, ctx, None);
                if let Some(edge) = ctx.edge.as_mut() {
                    edge.reject(rejection::INVALID_REQUEST);
                }
                respond_error(
                    session,
                    ctx.edge.as_ref(),
                    400,
                    "invalid_argument",
                    why,
                    |req, resp| self.cors.apply(req, resp, ctx.edge.as_ref()),
                )
                .await?;
                return Ok(true);
            }
        }

        // An unsafe request a page of another origin sent (ADR 0010).
        let addressed = container::forward::forwarded_host_of(session.req_header());
        let host = session
            .req_header()
            .headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .map(str::to_string);
        if let Some(why) = self.csrf.refusal(
            session.req_header(),
            &ctx.path,
            addressed.as_deref().or(host.as_deref()),
            &self.cors,
        )? {
            self.start_edge(session, ctx, None);
            if let Some(edge) = ctx.edge.as_mut() {
                edge.reject(rejection::CORS_REJECTED);
            }
            csrf::refuse(session, ctx.edge.as_ref(), &self.cors, &why).await?;
            return Ok(true);
        }

        // Resolve the target from the route table, before a connection is
        // opened, so an unroutable request costs nothing upstream — it is the
        // gateway, not the service, that decides what this gateway exposes —
        // and before Middleware, which is called knowing the route.
        let routed = match self.route(&ctx.method, &ctx.path) {
            Ok(routed) => routed,
            Err(miss) => {
                self.start_edge(session, ctx, None);
                if let Some(edge) = ctx.edge.as_mut() {
                    edge.reject(edge::route_miss(miss));
                }
                let detail = match miss {
                    RouteMiss::UnknownPath => "no endpoint is exposed on this gateway at this path",
                    RouteMiss::MethodNotAllowed => "this path is not served for this method",
                };
                return Err(pingora::Error::explain(
                    ErrorType::HTTPStatus(miss.status()),
                    detail,
                ));
            }
        };
        ctx.service = Some(routed.service.to_string());
        ctx.service_path = routed.service_path.clone();
        self.start_edge(session, ctx, Some(routed.matched()));
        // A page's WebSocket, which no browser holds to the policy.
        if let Some(why) = websocket::origin_refusal(
            session.req_header(),
            addressed.as_deref().or(host.as_deref()),
            &self.cors,
        )? {
            if let Some(edge) = ctx.edge.as_mut() {
                edge.reject(rejection::CORS_REJECTED);
            }
            websocket::refuse(session, ctx.edge.as_ref(), &self.cors, &why).await?;
            return Ok(true);
        }
        let arrival = Arrival {
            gateway: &self.name,
            host: host.as_deref(),
            client_ip: session
                .client_addr()
                .and_then(|a| a.as_inet())
                .map(|a| a.ip()),
            received: ctx.received,
            started: ctx.start,
        };
        ctx.middleware
            .request(
                &self.middleware,
                &routed,
                session,
                arrival,
                ctx.edge.as_mut(),
                &self.cors,
            )
            .await
    }

    async fn upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Box<HttpPeer>> {
        if ctx.service.is_none() {
            return Err(pingora::Error::explain(
                ErrorType::InternalError,
                "request_filter let a request through without routing it",
            ));
        }
        ctx.middleware.upstream_started();

        let sni = self.upstream.host.clone().unwrap_or_default();
        let mut peer = HttpPeer::new(self.upstream.addr, self.upstream.tls, sni);
        // Carry the client's protocol through, for the same reason the runtime
        // proxy does: a gRPC call downgraded to HTTP/1.1 loses its streams and
        // trailers even though the listener accepted it. A bridged gRPC-Web
        // call is gRPC from here, however it came.
        if session.is_http2() || grpc_web::bridged(session) {
            peer.options.alpn = ALPN::H2;
        }
        if let Some(edge) = ctx.edge.as_mut() {
            let req = session.req_header();
            edge.start_upstream(
                req.method.as_str(),
                ctx.service.as_deref(),
                false,
                self.upstream.tls,
                &self.upstream.addr.to_string(),
                req.uri.path_and_query().map_or("/", |pq| pq.as_str()),
            );
        }
        Ok(Box::new(peer))
    }

    fn fail_to_connect(
        &self,
        _session: &mut Session,
        _peer: &HttpPeer,
        ctx: &mut Self::CTX,
        e: Box<pingora::Error>,
    ) -> Box<pingora::Error> {
        if let Some(edge) = ctx.edge.as_mut() {
            edge.end_upstream(Some(&e));
        }
        ctx.middleware.upstream_ended();
        e
    }

    fn error_while_proxy(
        &self,
        peer: &HttpPeer,
        session: &mut Session,
        e: Box<pingora::Error>,
        ctx: &mut Self::CTX,
        client_reused: bool,
    ) -> Box<pingora::Error> {
        let e = edge::proxy_error(peer, session, e, client_reused);
        if let Some(edge) = ctx.edge.as_mut() {
            edge.end_upstream(Some(&e));
        }
        ctx.middleware.upstream_ended();
        e
    }

    async fn upstream_response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()>
    where
        Self::CTX: Send + Sync,
    {
        if let Some(edge) = ctx.edge.as_mut() {
            edge.upstream_response(upstream_response);
        }
        Ok(())
    }

    fn upstream_response_body_filter(
        &self,
        _session: &mut Session,
        _body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Option<Duration>> {
        if let (true, Some(edge)) = (end_of_stream, ctx.edge.as_mut()) {
            edge.end_upstream(None);
        }
        if end_of_stream {
            ctx.middleware.upstream_ended();
        }
        Ok(None)
    }

    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut pingora::http::RequestHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()>
    where
        Self::CTX: Send + Sync,
    {
        grpc_web::upstream_request(session, upstream_request)?;
        if let Some(host) = &self.upstream.host {
            upstream_request.insert_header("Host", host.as_str())?;
        }
        // Name the resolved service for the upstream. `insert_header` replaces,
        // which is the point: a client that sent its own `x-encore-service`
        // has it discarded here, so no one can reach a service this gateway
        // does not expose by asking for it directly.
        //
        // The path is forwarded untouched, unless the route rewrites it: then
        // the service is sent the path its route names, the query kept.
        if let Some(service) = &ctx.service {
            upstream_request.insert_header(SERVICE_HEADER, service.as_str())?;
        }
        if let Some(path) = &ctx.service_path {
            rewrite_path(upstream_request, path)?;
        }
        // Services trust call metadata, Request Context included, as
        // Encore's own, so a client may set none of it. What the gateway's
        // Middleware set, it may. In a test session, a request made for a
        // test says so in a field of Encore's own, which is kept: what the
        // app does for the request is then the test's.
        let test = self.edge.test_field(upstream_request).map(str::to_string);
        strip_underscored(upstream_request);
        strip_meta(upstream_request);
        strip_cron(upstream_request);
        ctx.middleware.write_context(upstream_request)?;
        if let Some(test) = test {
            upstream_request.insert_header(
                encore_reqauth::reqctx::header_name(encore_telemetry::propagation::TEST_FIELD),
                test,
            )?;
        }
        // Where it came from, for the span the proxy records.
        let host = session
            .req_header()
            .headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .map(str::to_string);
        if let Some(host) = host {
            upstream_request.insert_header("x-forwarded-host", host)?;
        }
        if let Some(client) = session.client_addr().and_then(|a| a.as_inet()) {
            let forwarded_for = match upstream_request.headers.get("x-forwarded-for") {
                Some(prior) => format!(
                    "{}, {}",
                    String::from_utf8_lossy(prior.as_bytes()),
                    client.ip()
                ),
                None => client.ip().to_string(),
            };
            upstream_request.insert_header("x-forwarded-for", forwarded_for)?;
        }
        // The span of this attempt is the parent of the proxy's span.
        if let Some(edge) = &ctx.edge {
            edge.inject(upstream_request)?;
        }
        // What the service is handed is the request its calls should carry
        // the context of.
        self.edge.mark(upstream_request)?;
        Ok(())
    }

    async fn response_filter(
        &self,
        session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()>
    where
        Self::CTX: Send + Sync,
    {
        ctx.middleware
            .response(upstream_response, ctx.edge.as_ref())
            .await;
        if let Some(edge) = &ctx.edge {
            edge.name_trace(upstream_response)?;
        }
        self.cors
            .apply(session.req_header(), upstream_response, ctx.edge.as_ref())?;
        Ok(())
    }

    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()>
    where
        Self::CTX: Send + Sync,
    {
        ctx.middleware.request_body(body, end_of_stream);
        if let (Some(span), Some(chunk)) = (&mut ctx.edge, body) {
            span.request_body(chunk);
        }
        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Option<Duration>>
    where
        Self::CTX: Send + Sync,
    {
        ctx.middleware.response_body(body, end_of_stream);
        if let (Some(span), Some(chunk)) = (&mut ctx.edge, body) {
            span.response_body(chunk);
        }
        Ok(None)
    }

    async fn response_trailer_filter(
        &self,
        _session: &mut Session,
        trailers: &mut http::HeaderMap,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Option<Bytes>>
    where
        Self::CTX: Send + Sync,
    {
        if let Some(span) = &mut ctx.edge {
            span.response_trailers(trailers);
        }
        Ok(None)
    }

    /// One structured line per request, once it has been served.
    ///
    /// Called for every request pingora finishes, including those the gateway
    /// answered itself (a preflight) and those it refused (an unrouted path),
    /// which is what makes this the access log rather than a proxy-only one.
    ///
    /// The level carries the outcome, so a reader filtering by level sees the
    /// requests worth looking at: a 4xx is usually the caller's mistake but is
    /// exactly what someone debugging "why does this 404" is looking for, and a
    /// 5xx (or no response at all) is the gateway's or the upstream's problem.
    async fn logging(&self, session: &mut Session, e: Option<&pingora::Error>, ctx: &mut Self::CTX)
    where
        Self::CTX: Send + Sync,
    {
        // No start means `request_filter` never ran, so there is no request to
        // report — pingora gave up before this became one.
        let Some(start) = ctx.start else { return };

        // A status of 0 means nothing was ever written downstream: the client
        // hung up, or the connection failed before a response existed.
        let status = session
            .response_written()
            .map_or(0, |resp| resp.status.as_u16());
        let duration_ms = start.elapsed().as_millis() as u64;
        // Pingora's `Display` leads with a space; trimmed so the field reads
        // cleanly in a log line.
        let error = e.map(|e| e.to_string().trim().to_string());

        macro_rules! emit {
            ($level:ident) => {
                tracing::$level!(
                    gateway = %self.name,
                    method = %ctx.method,
                    path = %ctx.path,
                    service = ctx.service.as_deref(),
                    encore.target.service.name = ctx.service.as_deref(),
                    encore.gateway.name = %self.name,
                    status = status,
                    duration_ms = duration_ms,
                    correlation_id = ctx.correlation_id.as_deref(),
                    error = error.as_deref(),
                    "request completed"
                )
            };
        }
        if self.access_log {
            edge::in_context(ctx.log_context(), || match status {
                0 => emit!(error),
                s if s >= 500 => emit!(error),
                s if s >= 400 => emit!(warn),
                _ => emit!(info),
            });
        }
        ctx.middleware.complete(session.req_header(), status, e);
        if let Some(mut edge) = ctx.edge.take() {
            edge.record_exchange(session.response_written());
            edge.end(status, e);
        }
    }

    async fn fail_to_proxy(
        &self,
        session: &mut Session,
        e: &pingora::Error,
        ctx: &mut Self::CTX,
    ) -> FailToProxy
    where
        Self::CTX: Send + Sync,
    {
        let code = match e.etype() {
            ErrorType::HTTPStatus(code) => *code,
            _ => match e.esource() {
                ErrorSource::Upstream => 502,
                ErrorSource::Downstream => 400,
                ErrorSource::Internal | ErrorSource::Unset => 500,
            },
        };

        let mut resp = match code {
            502 => error_resp::HTTP_502_RESPONSE.clone(),
            400 => error_resp::HTTP_400_RESPONSE.clone(),
            _ => error_resp::gen_error_response(code),
        };

        // The request's Middleware sees the gateway's error as it would a
        // service's: its response headers, and the (empty) body it meters.
        ctx.middleware.response(&mut resp, ctx.edge.as_ref()).await;
        ctx.middleware.response_body(&None, true);

        // Error responses need the CORS headers too: without them the browser
        // reports an opaque CORS failure instead of the actual status, which
        // is the difference between a debuggable 502 and a mystery.
        let log_context = ctx.log_context();
        if let Some(Err(e)) = ctx.edge.as_ref().map(|edge| edge.name_trace(&mut resp)) {
            edge::in_context(log_context.clone(), || {
                tracing::error!("failed naming the trace on error response: {e}")
            });
        }
        if let Err(e) = self
            .cors
            .apply(session.req_header(), &mut resp, ctx.edge.as_ref())
        {
            edge::in_context(log_context.clone(), || {
                tracing::error!("failed setting cors headers on error response: {e}")
            });
        }

        close_if_body_unread(session);
        session
            .write_response_header(Box::new(resp), true)
            .await
            .unwrap_or_else(|e| {
                edge::in_context(log_context, || {
                    tracing::error!("failed to send error response to downstream: {e}")
                });
            });

        FailToProxy {
            error_code: code,
            can_reuse_downstream: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edge::testing::{clients, server};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn wait_until_listening(addr: SocketAddr, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, async {
            loop {
                if TcpStream::connect(addr).await.is_ok() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .is_ok()
    }

    /// An upstream that counts the requests it receives, so a test can prove a
    /// preflight was answered by the gateway rather than forwarded.
    async fn spawn_upstream(hits: Arc<AtomicUsize>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let hits = hits.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let body = "upstream";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }

    async fn request(addr: SocketAddr, head: &str) -> String {
        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(head.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    /// A gateway allowing exactly one origin, in front of a counting upstream.
    async fn start_gateway(upstream: SocketAddr) -> (SocketAddr, tokio::sync::watch::Sender<bool>) {
        let cors = pb::gateway::Cors {
            allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                allowed_origins: vec!["https://allowed.example.com".to_string()],
            }),
            ..Default::default()
        };
        // A minimal table: the tests exercise CORS and forwarding, so one
        // route is enough to get past the router.
        let routes = [Route {
            path: "/users".to_string(),
            methods: vec!["GET".to_string(), "POST".to_string()],
            service: "users".to_string(),
            service_path: String::new(),
        }];
        let (gateway, conflicts) = Gateway::new(
            "api",
            Some(&cors),
            MetaHeaders::none(),
            &routes,
            Upstream {
                addr: upstream,
                host: Some("127.0.0.1".to_string()),
                tls: false,
            },
        )
        .unwrap();
        assert!(conflicts.is_empty());

        let addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();

        let addr = addr_listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        tokio::spawn(gateway.serve_listener(addr_listener, rx));
        assert!(
            wait_until_listening(addr, Duration::from_secs(5)).await,
            "gateway did not start listening"
        );
        (addr, tx)
    }

    /// A gateway handed a socket serves on that socket: its port is the one
    /// the caller bound, and it was never free for anything else to take.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serves_on_the_socket_it_is_handed() {
        let hits = Arc::new(AtomicUsize::new(0));
        let upstream = spawn_upstream(hits.clone()).await;
        let routes = [Route {
            path: "/users".to_string(),
            methods: vec!["GET".to_string()],
            service: "users".to_string(),
            service_path: String::new(),
        }];
        let (gateway, _) = Gateway::new(
            "api",
            None,
            MetaHeaders::none(),
            &routes,
            Upstream {
                addr: upstream,
                host: Some("127.0.0.1".to_string()),
                tls: false,
            },
        )
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (_tx, rx) = watch::channel(false);
        let served = tokio::spawn(gateway.serve_listener(listener, rx));

        // Listening from before the gateway started: nothing to wait for.
        let resp = request(
            addr,
            "GET /users HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "got:\n{resp}");
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(!served.is_finished());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn answers_preflight_itself_without_touching_the_upstream() {
        let hits = Arc::new(AtomicUsize::new(0));
        let upstream = spawn_upstream(hits.clone()).await;
        let (addr, shutdown) = start_gateway(upstream).await;

        let resp = request(
            addr,
            "OPTIONS /users HTTP/1.1\r\nHost: localhost\r\n\
             Origin: https://allowed.example.com\r\n\
             Access-Control-Request-Method: POST\r\n\
             connection: close\r\n\r\n",
        )
        .await;

        assert!(resp.contains("200"), "expected 200, got:\n{resp}");
        assert!(
            resp.to_lowercase()
                .contains("access-control-allow-origin: https://allowed.example.com"),
            "preflight must echo the allowed origin, got:\n{resp}"
        );
        // The whole point of answering it here: the gateway's policy decides,
        // so the upstream is never consulted.
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "preflight must not reach the upstream"
        );

        let _ = shutdown.send(true);
    }

    /// A page's WebSocket is held to the policy; the gateway's own page's,
    /// and one that is no page's, are not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refuses_a_websocket_of_an_origin_not_allowed() {
        let hits = Arc::new(AtomicUsize::new(0));
        let upstream = spawn_upstream(hits.clone()).await;
        let (addr, shutdown) = start_gateway(upstream).await;
        let handshake = |connection: &str, headers: &str| {
            format!(
                "GET /users HTTP/1.1\r\nHost: localhost:4000\r\nUpgrade: websocket\r\n\
                 Connection: {connection}\r\n{headers}\r\n"
            )
        };

        // The connection is closed after the answer.
        let refused = handshake("Upgrade", "Origin: https://evil.example\r\n");
        let resp = request(addr, &refused).await;
        assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
        assert!(
            resp.ends_with(
                r#"{"code":"permission_denied","message":"the gateway does not let this page open a WebSocket: origin not allowed","details":null}"#
            ),
            "{resp}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        for headers in [
            "",
            "Origin: https://allowed.example.com\r\n",
            "Origin: http://localhost:4000\r\nCookie: a=b\r\n",
            // As a tunnel in front of it says it was addressed.
            "Origin: https://x.tunnel.example\r\nX-Forwarded-Host: x.tunnel.example\r\n",
        ] {
            let resp = request(addr, &handshake("Upgrade, close", headers)).await;
            assert!(resp.starts_with("HTTP/1.1 200"), "{headers}: {resp}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 4);

        let _ = shutdown.send(true);
    }

    /// An unsafe request a page of another origin sends is refused before
    /// the service sees it; one of an origin the policy allows, of the
    /// gateway's own page, or of no page, is not (ADR 0010).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refuses_a_cross_origin_post_the_policy_does_not_trust() {
        let hits = Arc::new(AtomicUsize::new(0));
        let upstream = spawn_upstream(hits.clone()).await;
        let (addr, shutdown) = start_gateway(upstream).await;
        let post = |headers: &str| {
            format!(
                "POST /users HTTP/1.1\r\nHost: localhost:4000\r\n\
                 Content-Type: text/plain\r\nContent-Length: 2\r\n\
                 connection: close\r\n{headers}\r\n{{}}"
            )
        };

        let resp = request(
            addr,
            &post("Origin: https://evil.example\r\nSec-Fetch-Site: cross-site\r\n"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
        assert!(
            resp.ends_with(
                r#"{"code":"permission_denied","message":"cross-origin POST from https://evil.example: origin not trusted, as the CORS policy does not allow it (origin not allowed), and path not exempt. To let it through, allow the origin in the gateway's cors, list it in csrf.trusted_origins, or exempt the path in csrf.insecure_bypass_patterns","details":null}"#
            ),
            "{resp}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        for headers in [
            "",
            "Origin: https://allowed.example.com\r\nSec-Fetch-Site: cross-site\r\n",
            "Origin: http://localhost:4000\r\nSec-Fetch-Site: same-origin\r\nCookie: a=b\r\n",
            // A browser older than Sec-Fetch-Site, on the page of a tunnel in
            // front of it.
            "Origin: https://x.tunnel.example\r\nX-Forwarded-Host: x.tunnel.example\r\n",
        ] {
            let resp = request(addr, &post(headers)).await;
            assert!(resp.starts_with("HTTP/1.1 200"), "{headers}: {resp}");
        }
        assert_eq!(hits.load(Ordering::SeqCst), 4);

        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forwards_real_requests_and_adds_cors_headers() {
        let hits = Arc::new(AtomicUsize::new(0));
        let upstream = spawn_upstream(hits.clone()).await;
        let (addr, shutdown) = start_gateway(upstream).await;

        let resp = request(
            addr,
            "GET /users HTTP/1.1\r\nHost: localhost\r\n\
             Origin: https://allowed.example.com\r\nconnection: close\r\n\r\n",
        )
        .await;

        assert!(resp.contains("200"), "expected 200, got:\n{resp}");
        assert!(resp.ends_with("upstream"), "must reach upstream:\n{resp}");
        assert!(
            resp.to_lowercase()
                .contains("access-control-allow-origin: https://allowed.example.com"),
            "response must carry CORS headers, got:\n{resp}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let _ = shutdown.send(true);
    }

    /// An upstream that records the full request head it received, so a test
    /// can assert what the gateway named as the target service.
    async fn spawn_recording_upstream(seen: Arc<std::sync::Mutex<Vec<String>>>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    seen.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&buf[..n]).to_string());
                    let resp =
                        "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }

    /// A gateway with a small route table, permissive CORS, in front of a
    /// recording upstream.
    async fn start_routing_gateway(
        upstream: SocketAddr,
    ) -> (SocketAddr, tokio::sync::watch::Sender<bool>) {
        let routes = [
            Route {
                path: "/users/{id}".to_string(),
                methods: vec!["GET".to_string()],
                service: "users".to_string(),
                service_path: String::new(),
            },
            Route {
                path: "/orders".to_string(),
                methods: vec!["POST".to_string()],
                service: "orders".to_string(),
                service_path: String::new(),
            },
            // An expose rule's `src` and `dst`: every method, rewritten.
            Route {
                path: "/api/blogpost/{id}/comments".to_string(),
                methods: Vec::new(),
                service: "blog".to_string(),
                service_path: "/blogpost/comment/{id}".to_string(),
            },
        ];
        let (gateway, conflicts) = Gateway::new(
            "api",
            None,
            MetaHeaders::none(),
            &routes,
            Upstream {
                addr: upstream,
                host: Some("127.0.0.1".to_string()),
                tls: false,
            },
        )
        .unwrap();
        assert!(conflicts.is_empty());
        assert_eq!(gateway.route_count(), 3);

        let addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();

        let addr = addr_listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        tokio::spawn(gateway.serve_listener(addr_listener, rx));
        assert!(
            wait_until_listening(addr, Duration::from_secs(5)).await,
            "gateway did not start listening"
        );
        (addr, tx)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn routes_by_method_and_path_and_names_the_service_upstream() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown) = start_routing_gateway(upstream).await;

        // The request names only its own path; the gateway works out the rest.
        let resp = request(
            addr,
            "GET /users/42 HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "expected 200, got:\n{resp}");

        let head = seen.lock().unwrap().first().cloned().expect("upstream hit");
        let lower = head.to_lowercase();
        assert!(
            lower.contains("x-encore-service: users"),
            "the gateway must name the resolved service, got:\n{head}"
        );
        // The path is the endpoint's own; nothing is stripped.
        assert!(head.starts_with("GET /users/42 "), "got:\n{head}");

        let _ = shutdown.send(true);
    }

    /// A route that rewrites sends the service the path it names, filled
    /// from the request's, the query string kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rewritten_route_is_forwarded_at_its_service_path() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown) = start_routing_gateway(upstream).await;

        let resp = request(
            addr,
            "DELETE /api/blogpost/7/comments?sort=new&page=2 HTTP/1.1\r\nHost: localhost\r\n\
             connection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "expected 200, got:\n{resp}");

        let head = seen.lock().unwrap().first().cloned().expect("upstream hit");
        assert!(
            head.starts_with("DELETE /blogpost/comment/7?sort=new&page=2 "),
            "got:\n{head}"
        );
        assert!(
            head.to_lowercase().contains("x-encore-service: blog"),
            "got:\n{head}"
        );

        let _ = shutdown.send(true);
    }

    /// A path is routed with its segments decoded and sent on as it arrived.
    /// Non-canonical or ambiguous paths are refused by default (ADR 0009).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_path_is_routed_decoded_and_an_encoded_slash_is_refused() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown) = start_routing_gateway(upstream).await;

        let resp = request(
            addr,
            "GET /users/4%3a%20x?q=%2F HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "expected 200, got:\n{resp}");
        let head = seen.lock().unwrap().first().cloned().expect("upstream hit");
        assert!(
            head.starts_with("GET /users/4%3a%20x?q=%2F "),
            "got:\n{head}"
        );

        for path in [
            "/users/4%2F2",
            "/users/4%5c2",
            "/users/%2e%2e",
            "/users/4%2",
            "/users//4",
            "/us%65rs/4",
            "/users/4%00",
            "/users/%ff",
        ] {
            let resp = request(
                addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n"),
            )
            .await;
            assert!(resp.starts_with("HTTP/1.1 400"), "{path}: got:\n{resp}");
            assert!(
                resp.contains(r#""code":"invalid_argument""#),
                "{path}: got:\n{resp}"
            );
        }
        assert_eq!(seen.lock().unwrap().len(), 1);

        let _ = shutdown.send(true);
    }

    /// With `encoded_slashes` and `duplicate_slashes` set to `normalize`, the
    /// gateway rewrites `%2F` and `//` before routing and forwarding, while
    /// still refusing dot segments and other always-invalid paths (ADR 0009).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn path_policy_normalizes_encoded_and_duplicate_slashes_before_routing_and_forwarding() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let routes = [
            Route {
                path: "/users/{id}".to_string(),
                methods: vec!["GET".to_string()],
                service: "users".to_string(),
                service_path: String::new(),
            },
            Route {
                path: "/api/blogpost/{id}/comments".to_string(),
                methods: Vec::new(),
                service: "blog".to_string(),
                service_path: "/blogpost/comment/{id}".to_string(),
            },
        ];
        let (gateway, conflicts) = Gateway::new(
            "api",
            None,
            MetaHeaders::none(),
            &routes,
            Upstream {
                addr: upstream,
                host: Some("127.0.0.1".to_string()),
                tls: false,
            },
        )
        .unwrap();
        assert!(conflicts.is_empty());
        let gateway = gateway.with_paths(PathPolicy {
            encoded_slashes: PathAction::Normalize,
            duplicate_slashes: PathAction::Normalize,
        });
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, rx) = watch::channel(false);
        tokio::spawn(gateway.serve_listener(listener, rx));
        assert!(wait_until_listening(addr, Duration::from_secs(5)).await);

        // `%2F` and `//` normalize to `/users/42` before routing and forwarding.
        let resp = request(
            addr,
            "GET //users%2F%2F42?q=%2F HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "got:\n{resp}");
        let head = seen.lock().unwrap().last().cloned().expect("upstream hit");
        assert!(head.starts_with("GET /users/42?q=%2F "), "got:\n{head}");

        // `/users/1%2Finternal` normalizes to `/users/1/internal`, which does
        // not match `/users/{id}` and returns 404 (never reaches an unexposed
        // route beneath `/users/{id}`).
        let resp = request(
            addr,
            "GET /users/1%2Finternal HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 404"), "got:\n{resp}");

        // Rewriting routes also run on the normalized path.
        let resp = request(
            addr,
            "GET /api//blogpost%2F7//comments HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "got:\n{resp}");
        let head = seen.lock().unwrap().last().cloned().expect("upstream hit");
        assert!(head.starts_with("GET /blogpost/comment/7 "), "got:\n{head}");

        // Dot segments revealed by `%2F`, and encoded unreserved chars, are still refused.
        for path in ["/users/..%2Fadmin", "/us%65rs/42", "/users/4%5c2"] {
            let resp = request(
                addr,
                &format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n"),
            )
            .await;
            assert!(resp.starts_with("HTTP/1.1 400"), "{path}: got:\n{resp}");
        }
        assert_eq!(seen.lock().unwrap().len(), 2);

        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unrouted_request_never_reaches_the_upstream() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown) = start_routing_gateway(upstream).await;

        // No route on this gateway.
        let resp = request(
            addr,
            "GET /nope HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("404"), "expected 404, got:\n{resp}");

        // Right path, wrong verb: distinguishable guidance.
        let resp = request(
            addr,
            "DELETE /users/42 HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("405"), "expected 405, got:\n{resp}");

        assert!(
            seen.lock().unwrap().is_empty(),
            "an unroutable request must cost the upstream nothing"
        );

        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_client_supplied_service_header_is_discarded() {
        // Honouring it would let anyone reach a service the gateway does not
        // expose, which would make `expose` decorative.
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown) = start_routing_gateway(upstream).await;

        let resp = request(
            addr,
            "GET /users/42 HTTP/1.1\r\nHost: localhost\r\n\
             x-encore-service: secrets\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "got:\n{resp}");

        let head = seen.lock().unwrap().first().cloned().expect("upstream hit");
        let lower = head.to_lowercase();
        assert!(
            lower.contains("x-encore-service: users"),
            "the gateway's own resolution must win, got:\n{head}"
        );
        assert!(
            !lower.contains("secrets"),
            "the client's target must not survive, got:\n{head}"
        );

        let _ = shutdown.send(true);
    }

    /// Services trust call metadata as Encore's, so a client sets none: not
    /// a caller, a user, nor Request Context.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn call_metadata_a_client_sends_is_stripped() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown) = start_routing_gateway(upstream).await;

        let resp = request(
            addr,
            "GET /users/42 HTTP/1.1\r\nHost: localhost\r\n\
             x-encore-meta-caller: api:admin.Root\r\n\
             X-Encore-Meta-UserID: root\r\n\
             x-encore-meta-ctx-user: eyJpZCI6MH0\r\n\
             x_encore_meta_ctx_user: eyJpZCI6MH0\r\n\
             x_encore-meta_ctx-user: eyJpZCI6MH0\r\n\
             x_encore_cron_execution: forged\r\n\
             x-keep: 1\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "got:\n{resp}");

        let head = seen.lock().unwrap().first().cloned().expect("upstream hit");
        let lower = head.to_lowercase();
        assert!(!lower.contains("x-encore-meta-"), "got:\n{head}");
        // Nor in a spelling a WSGI app reads as Encore's.
        assert!(!lower.contains("eyjpzci6mh0"), "got:\n{head}");
        assert!(!lower.contains("x_encore"), "got:\n{head}");
        assert!(lower.contains("x-keep: 1"), "got:\n{head}");

        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withholds_the_allow_origin_header_from_a_disallowed_origin() {
        let hits = Arc::new(AtomicUsize::new(0));
        let upstream = spawn_upstream(hits.clone()).await;
        let (addr, shutdown) = start_gateway(upstream).await;

        let resp = request(
            addr,
            "GET /users HTTP/1.1\r\nHost: localhost\r\n\
             Origin: https://evil.example.com\r\nconnection: close\r\n\r\n",
        )
        .await;

        // CORS is enforced by the browser, not the server: the request still
        // reaches the upstream, but without the header the browser refuses to
        // hand the response to the page.
        assert!(
            !resp.to_lowercase().contains("access-control-allow-origin"),
            "a disallowed origin must not be echoed, got:\n{resp}"
        );

        let _ = shutdown.send(true);
    }

    /// Captures the request log. The gateway serves on pingora's own threads,
    /// so only the *global* subscriber sees its events — which can be installed
    /// once per process, hence the `OnceLock` and the shared buffer.
    pub(crate) fn captured_logs() -> Arc<std::sync::Mutex<Vec<u8>>> {
        static BUF: std::sync::OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> =
            std::sync::OnceLock::new();
        BUF.get_or_init(|| {
            let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
            struct Writer(Arc<std::sync::Mutex<Vec<u8>>>);
            impl std::io::Write for Writer {
                fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                    self.0.lock().unwrap().extend_from_slice(data);
                    Ok(data.len())
                }
                fn flush(&mut self) -> std::io::Result<()> {
                    Ok(())
                }
            }
            let sink = buf.clone();
            let _ = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_ansi(false)
                .with_writer(move || Writer(sink.clone()))
                .try_init();
            buf
        })
        .clone()
    }

    /// The captured log, as text.
    fn log_text(buf: &Arc<std::sync::Mutex<Vec<u8>>>) -> String {
        String::from_utf8_lossy(&buf.lock().unwrap()).into_owned()
    }

    /// Waits for a line containing *every* needle, so a test does not race the
    /// log write (which happens after the response reaches the client). All of
    /// them, because the buffer is shared by every test in the process and both
    /// lines of one request mention its path.
    pub(crate) async fn wait_for_log(
        buf: &Arc<std::sync::Mutex<Vec<u8>>>,
        needles: &[&str],
    ) -> String {
        for _ in 0..250 {
            let text = log_text(buf);
            if let Some(line) = text.lines().find(|l| needles.iter().all(|n| l.contains(n))) {
                return line.to_string();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no log line containing {needles:?} in:\n{}", log_text(buf));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn logs_a_served_request_with_its_service_status_and_duration() {
        let buf = captured_logs();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown) = start_routing_gateway(upstream).await;

        let resp = request(
            addr,
            "GET /users/4242 HTTP/1.1\r\nHost: localhost\r\n\
             X-Correlation-ID: corr-abc\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "got:\n{resp}");

        let line = wait_for_log(&buf, &["request completed", "path=/users/4242"]).await;
        assert!(line.contains("request completed"), "{line}");
        assert!(line.contains("status=200"), "{line}");
        assert!(line.contains("method=GET"), "{line}");
        // The resolved service, which is the gateway's own contribution and the
        // reason this log is worth more than the upstream's.
        assert!(line.contains(r#"service="users""#), "{line}");
        assert!(line.contains("duration_ms="), "{line}");
        assert!(line.contains("gateway=api"), "{line}");
        // A caller-supplied id ties this to whatever the caller was doing.
        assert!(line.contains("corr-abc"), "{line}");
        assert!(
            line.contains("INFO"),
            "a served request is not a problem: {line}"
        );

        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn logs_a_request_the_router_refused_at_warn_with_no_service() {
        // The case someone is looking at when they ask "why is this 404ing" —
        // it never reaches an upstream, so only the gateway can report it.
        let buf = captured_logs();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown) = start_routing_gateway(upstream).await;

        let _ = request(
            addr,
            "GET /no-such-route HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;

        let line = wait_for_log(&buf, &["request completed", "path=/no-such-route"]).await;
        assert!(line.contains("status=404"), "{line}");
        assert!(line.contains("WARN"), "a 4xx is worth surfacing: {line}");
        assert!(
            !line.contains("service="),
            "an unrouted request never resolved a service: {line}"
        );
        assert_eq!(seen.lock().unwrap().len(), 0, "must not reach the upstream");

        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn logs_a_preflight_the_gateway_answered_itself() {
        // Answered in `request_filter`, so it never reaches `upstream_peer`.
        // Recording the request there is what keeps it in the log.
        let buf = captured_logs();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown) = start_routing_gateway(upstream).await;

        let _ = request(
            addr,
            "OPTIONS /users/7 HTTP/1.1\r\nHost: localhost\r\n\
             Origin: https://allowed.example.com\r\n\
             Access-Control-Request-Method: GET\r\nconnection: close\r\n\r\n",
        )
        .await;

        let line = wait_for_log(&buf, &["request completed", "path=/users/7"]).await;
        assert!(line.contains("status=200"), "{line}");
        assert!(line.contains("request completed"), "{line}");

        let _ = shutdown.send(true);
    }

    // --- spans ---

    /// The local run's shape: a gateway with permissive CORS for one origin
    /// and one route, in front of the run proxy, which hands every request to
    /// `service`; both record in a collecting pipeline at `ratio`, which
    /// names the endpoints `users` declares.
    async fn start_traced_gateway(
        service: SocketAddr,
        ratio: f64,
    ) -> (
        SocketAddr,
        tokio::sync::watch::Sender<bool>,
        Arc<edge::testing::Recorded>,
    ) {
        let (tracer, spans) = edge::testing::tracer(ratio);
        let tracer = tracer.with_routes(users_routes());
        let proxy = start_run_proxy(service, tracer.clone(), false).await;
        let (addr, tx) = serve_traced_gateway(proxy, tracer).await;
        (addr, tx, spans)
    }

    /// [`start_traced_gateway`]'s gateway alone, in front of `upstream`, which
    /// stands in for the run proxy.
    async fn start_traced_gateway_alone(
        upstream: SocketAddr,
        ratio: f64,
    ) -> (
        SocketAddr,
        tokio::sync::watch::Sender<bool>,
        Arc<edge::testing::Recorded>,
    ) {
        let (tracer, spans) = edge::testing::tracer(ratio);
        let (addr, tx) = serve_traced_gateway(upstream, tracer).await;
        (addr, tx, spans)
    }

    /// The endpoints `users` declares.
    fn users_routes() -> EndpointRoutes {
        use encore_runtimecfg::pb::{Endpoint, Redaction, endpoint::Recording};
        let routes = [router::ServiceRoute {
            path: "/users/{id}".to_string(),
            methods: vec!["GET".to_string(), "POST".to_string()],
            endpoint: Some(Endpoint {
                name: "Get".to_string(),
                handler: String::new(),
                body_limit: None,
                recording: Some(Recording::Redaction(Redaction::default())),
                ..Default::default()
            }),
        }];
        EndpointRoutes::new([("users", &routes[..])])
    }

    /// The run proxy, every service at `service`, recording with `tracer`,
    /// marking what it hands services when `check`.
    async fn start_run_proxy(service: SocketAddr, tracer: EdgeTracer, check: bool) -> SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = watch::channel(false);
        let mut proxy = encore_runtime_proxy::Proxy::new(Arc::new(OneUpstream(service)))
            .with_tracer(Arc::new(tracer));
        if check {
            proxy = proxy.with_propagation_check();
        }
        tokio::spawn(async move {
            // Serving until the test ends.
            let _stop = stop;
            proxy.serve_listener(listener, stopped).await
        });
        assert!(wait_until_listening(addr, Duration::from_secs(5)).await);
        addr
    }

    /// The gateway of [`start_traced_gateway`], in front of `upstream`,
    /// recording with `tracer`.
    async fn serve_traced_gateway(
        upstream: SocketAddr,
        tracer: EdgeTracer,
    ) -> (SocketAddr, tokio::sync::watch::Sender<bool>) {
        let cors = pb::gateway::Cors {
            allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                allowed_origins: vec!["https://allowed.example.com".to_string()],
            }),
            ..Default::default()
        };
        let routes = [Route {
            path: "/users/{id}".to_string(),
            methods: vec!["GET".to_string(), "POST".to_string()],
            service: "users".to_string(),
            service_path: String::new(),
        }];
        let (gateway, _) = Gateway::new(
            "api",
            Some(&cors),
            MetaHeaders::none(),
            &routes,
            Upstream {
                addr: upstream,
                host: Some("127.0.0.1".to_string()),
                tls: false,
            },
        )
        .unwrap();
        let gateway = gateway.with_telemetry(tracer);
        let addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = addr_listener.local_addr().unwrap();
        let (tx, rx) = watch::channel(false);
        tokio::spawn(gateway.serve_listener(addr_listener, rx));
        assert!(wait_until_listening(addr, Duration::from_secs(5)).await);
        (addr, tx)
    }

    /// In a test session, a request says which test it is made for in a
    /// Request Context field of Encore's own, which a gateway passes on: the
    /// one piece of call metadata a client may set, and only there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn under_test_a_request_keeps_the_test_it_is_made_for() {
        let field = encore_reqauth::reqctx::encode(b"\"4f2a91c03b7d5e68\"");
        let head = format!(
            "GET /users/42 HTTP/1.1\r\nHost: localhost\r\n\
             x-encore-meta-ctx-encore-test: {field}\r\n\
             x-encore-meta-ctx-user: eyJpZCI6MH0\r\n\
             x-encore-meta-caller: api:admin.Root\r\n\
             connection: close\r\n\r\n"
        );
        let sent_on = |tracer: EdgeTracer| {
            let head = head.clone();
            async move {
                let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
                let upstream = spawn_recording_upstream(seen.clone()).await;
                let (addr, shutdown) = serve_traced_gateway(upstream, tracer).await;
                let resp = request(addr, &head).await;
                assert!(resp.contains("200"), "got:\n{resp}");
                let _ = shutdown.send(true);
                let head = seen.lock().unwrap().first().cloned().expect("upstream hit");
                head.to_lowercase()
            }
        };

        let under_test = encore_telemetry::ResourceConfig {
            env_type: encore_telemetry::semconv::value::encore_env_type::TEST.to_string(),
            ..Default::default()
        };
        let (tracer, _) = edge::testing::tracer_of(under_test, 1.0);
        let sent = sent_on(tracer).await;
        let kept = format!("x-encore-meta-ctx-encore-test: {}", field.to_lowercase());
        assert!(sent.contains(&kept), "got:\n{sent}");
        assert!(!sent.contains("x-encore-meta-ctx-user"), "got:\n{sent}");
        assert!(!sent.contains("x-encore-meta-caller"), "got:\n{sent}");

        // Anywhere else it is a client's claim, as the rest is.
        let (tracer, _) = edge::testing::tracer(1.0);
        let sent = sent_on(tracer).await;
        assert!(!sent.contains("x-encore-meta-"), "got:\n{sent}");
    }

    /// The finished spans once there are `n`: a span ends once its request
    /// is logged, after the response.
    async fn wait_for_spans(
        spans: &edge::testing::Recorded,
        n: usize,
    ) -> Vec<encore_telemetry::otlp::trace::v1::Span> {
        for _ in 0..250 {
            if spans.spans().len() >= n {
                return spans.spans();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("expected {n} spans, got {:?}", spans.spans());
    }

    /// The spans once there are exactly `n`, and no more come.
    async fn exactly(
        spans: &edge::testing::Recorded,
        n: usize,
    ) -> Vec<encore_telemetry::otlp::trace::v1::Span> {
        wait_for_spans(spans, n).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let got = spans.spans();
        assert_eq!(got.len(), n, "{got:?}");
        got
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn attr<'s>(span: &'s encore_telemetry::otlp::trace::v1::Span, key: &str) -> Option<&'s str> {
        encore_telemetry::testing::str_attr(span, key)
    }

    fn status_code_of(span: &encore_telemetry::otlp::trace::v1::Span) -> Option<i64> {
        encore_telemetry::testing::i64_attr(span, "http.response.status_code")
    }

    fn is_error(span: &encore_telemetry::otlp::trace::v1::Span) -> bool {
        span.status.as_ref().is_some_and(|s| s.code == 2)
    }

    /// Whether `span` records any header.
    fn has_headers(span: &encore_telemetry::otlp::trace::v1::Span) -> bool {
        span.attributes
            .iter()
            .any(|kv| kv.key.starts_with("http.") && kv.key.contains(".header."))
    }

    /// The span of `spans` of `kind` recorded under `service`.
    fn of<'s>(
        recorded: &edge::testing::Recorded,
        spans: &'s [encore_telemetry::otlp::trace::v1::Span],
        kind: i32,
        service: &str,
    ) -> &'s encore_telemetry::otlp::trace::v1::Span {
        let found: Vec<_> = spans
            .iter()
            .filter(|s| s.kind == kind && recorded.service_of(s).as_deref() == Some(service))
            .collect();
        let [span] = found[..] else {
            panic!("not one {kind} span of {service}: {spans:?}")
        };
        span
    }

    /// How many payload events of each kind `recorded` holds, and whether
    /// every one is in the context of a `SERVER` span under `service`.
    fn payloads(recorded: &edge::testing::Recorded, service: &str) -> (usize, usize, bool) {
        let logs = recorded.logs();
        let spans = recorded.spans();
        let kind = |k: &str| {
            logs.iter()
                .filter(|r| {
                    r.attributes.iter().any(|kv| {
                        kv.key == "encore.payload.kind"
                            && matches!(
                                kv.value.as_ref().and_then(|v| v.value.as_ref()),
                                Some(encore_telemetry::otlp::common::v1::any_value::Value::StringValue(s)) if s == k
                            )
                    })
                })
                .count()
        };
        let placed = logs.iter().all(|r| {
            spans.iter().any(|s| {
                s.span_id == r.span_id
                    && s.kind == edge::testing::SERVER
                    && recorded.service_of(s).as_deref() == Some(service)
            })
        });
        (kind("request"), kind("response"), placed)
    }

    fn traceparent_of(head: &str) -> &str {
        head.lines()
            .find_map(|l| {
                let (name, value) = l.split_once(':')?;
                name.eq_ignore_ascii_case("traceparent")
                    .then_some(value.trim())
            })
            .unwrap_or_else(|| panic!("no traceparent in {head}"))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_response_names_the_trace_its_request_is_recorded_in() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen).await;
        let (addr, shutdown, spans) = start_traced_gateway(upstream, 1.0).await;

        // Handed on to the run proxy, and answered by the gateway.
        let routed = request(
            addr,
            "GET /users/42 HTTP/1.1\r\nHost: localhost:4000\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(routed.contains(" 200 "), "{routed}");
        let missed = request(
            addr,
            "GET /nope HTTP/1.1\r\nHost: localhost:4000\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(missed.contains(" 404 "), "{missed}");

        let got = wait_for_spans(&spans, 5).await;
        for resp in [&routed, &missed] {
            let trace = resp
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case(edge::TRACE_ID_HEADER)
                        .then(|| value.trim())
                })
                .unwrap_or_else(|| panic!("no trace id in {resp}"));
            assert!(
                got.iter()
                    .any(|s| s.kind == edge::testing::SERVER && hex(&s.trace_id) == trace),
                "{resp}\n{got:?}"
            );
        }
        let _ = shutdown.send(true);
    }

    /// The local trace: the gateway's span and its request to the run proxy,
    /// then the proxy's, under the service, and its request to the service.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_routed_request_is_recorded_at_each_hop_in_the_clients_trace() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown, spans) = start_traced_gateway(upstream, 1.0).await;
        let trace = "4bf92f3577b34da6a3ce929d0e0e4736";

        let resp = request(
            addr,
            &format!(
                "GET /users/42 HTTP/1.1\r\nHost: localhost:4000\r\n\
                 traceparent: 00-{trace}-00f067aa0ba902b7-00\r\n\
                 tracestate: vendor=abc\r\nconnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.contains("200"), "{resp}");

        let got = exactly(&spans, 4).await;
        let entry = of(&spans, &got, edge::testing::SERVER, "api");
        let sent = of(&spans, &got, edge::testing::CLIENT, "api");
        let hop = of(&spans, &got, edge::testing::SERVER, "users");
        let handed = of(&spans, &got, edge::testing::CLIENT, "users");

        // The gateway's: the entry, deciding the client's trace sampled,
        // with the route for the path, the service's rules being the
        // proxy's to apply.
        assert_eq!(entry.name, "GET /users/{id}");
        assert_eq!(attr(entry, "url.path"), Some("/users/{id}"));
        assert_eq!(hex(&entry.trace_id), trace);
        assert_eq!(hex(&entry.parent_span_id), "00f067aa0ba902b7");
        assert_eq!(attr(entry, "http.route"), Some("/users/{id}"));
        assert_eq!(attr(entry, "server.address"), Some("localhost"));
        assert_eq!(attr(entry, "encore.endpoint.name"), None);
        assert!(!has_headers(entry), "the proxy records them: {entry:?}");
        assert_eq!(sent.name, "GET /users/{id}");
        assert_eq!(sent.parent_span_id, entry.span_id);
        assert_eq!(attr(sent, "encore.endpoint.name"), None);

        // The proxy's, under the service, continuing the gateway's.
        assert_eq!(hop.name, "GET /users/{id}");
        assert_eq!(hop.trace_id, entry.trace_id);
        assert_eq!(hop.parent_span_id, sent.span_id);
        assert_eq!(attr(hop, "http.route"), Some("/users/{id}"));
        assert_eq!(attr(hop, "encore.endpoint.name"), Some("Get"));
        assert_eq!(attr(hop, "client.address"), Some("127.0.0.1"));
        assert!(has_headers(hop), "{hop:?}");
        assert_eq!(status_code_of(hop), Some(200));
        assert_eq!(handed.name, "GET /users/{id}");
        assert_eq!(handed.parent_span_id, hop.span_id);
        assert_eq!(attr(handed, "encore.endpoint.name"), Some("Get"));
        assert_eq!(
            attr(handed, "url.full"),
            Some(format!("http://{upstream}/users/42").as_str())
        );

        let head = seen.lock().unwrap().first().cloned().unwrap();
        assert_eq!(
            traceparent_of(&head),
            format!("00-{trace}-{}-01", hex(&handed.span_id))
        );
        assert!(head.contains("tracestate: vendor=abc"), "{head}");
        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_captured_exchange_is_the_run_proxys_once() {
        // Answers once it has read the whole request.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut seen = Vec::new();
            let mut buf = [0u8; 2048];
            while !seen.ends_with(b"hello") {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0, "the request ended early");
                seen.extend_from_slice(&buf[..n]);
            }
            let resp = "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: 2\r\n\
                        connection: close\r\n\r\nok";
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        let (addr, shutdown, recorded) = start_traced_gateway(upstream, 1.0).await;

        let resp = request(
            addr,
            "POST /users/1 HTTP/1.1\r\nHost: localhost\r\ncontent-length: 5\r\n\
             authorization: Bearer secret\r\nconnection: close\r\n\r\nhello",
        )
        .await;
        assert!(resp.ends_with("ok"), "{resp}");

        let got = exactly(&recorded, 4).await;
        let hop = of(&recorded, &got, edge::testing::SERVER, "users");
        // Headers and payloads are the proxy's span's alone.
        for span in &got {
            assert_eq!(has_headers(span), span.span_id == hop.span_id, "{span:?}");
        }
        let header = |key: &str| {
            let value = hop
                .attributes
                .iter()
                .find(|kv| kv.key == key)?
                .value
                .clone()?;
            match value.value? {
                encore_telemetry::otlp::common::v1::any_value::Value::ArrayValue(a) => Some(
                    a.values
                        .into_iter()
                        .filter_map(|v| match v.value? {
                            encore_telemetry::otlp::common::v1::any_value::Value::StringValue(
                                s,
                            ) => Some(s),
                            _ => None,
                        })
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            }
        };
        assert_eq!(
            header("http.request.header.content-length"),
            Some(vec!["5".to_string()])
        );
        assert_eq!(
            header("http.request.header.authorization"),
            Some(vec![edge::REDACTED.to_string()])
        );
        assert_eq!(
            header("http.response.header.content-type"),
            Some(vec!["text/plain".to_string()])
        );
        assert_eq!(payloads(&recorded, "users"), (1, 1, true));
        let bodies: Vec<_> = recorded
            .logs()
            .into_iter()
            .map(|r| r.body.and_then(|b| b.value))
            .collect();
        use encore_telemetry::otlp::common::v1::any_value::Value::StringValue;
        assert_eq!(
            bodies,
            [
                Some(StringValue("hello".into())),
                Some(StringValue("ok".into()))
            ]
        );
        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_trace_drops_the_clients_tracestate() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown, spans) = start_traced_gateway(upstream, 1.0).await;

        let resp = request(
            addr,
            "GET /users/42 HTTP/1.1\r\nHost: localhost\r\ntraceparent: garbage\r\n\
             tracestate: vendor=abc\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "{resp}");
        let got = exactly(&spans, 4).await;
        let entry = of(&spans, &got, edge::testing::SERVER, "api");
        assert!(entry.parent_span_id.is_empty(), "a new trace's root");
        let head = seen.lock().unwrap().first().cloned().unwrap();
        assert!(!head.to_lowercase().contains("tracestate"), "{head}");
        let _ = shutdown.send(true);
    }

    /// With the propagation check on, what the gateway forwards is marked:
    /// a new trace has the mark alone, a continued one the mark first. With
    /// it off, nothing is added.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_the_check_on_what_is_forwarded_is_marked() {
        for check in [true, false] {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            let upstream = spawn_recording_upstream(seen.clone()).await;
            let routes = [Route {
                path: "/users/{id}".to_string(),
                methods: vec!["GET".to_string()],
                service: "users".to_string(),
                service_path: String::new(),
            }];
            let (gateway, _) = Gateway::new(
                "api",
                None,
                MetaHeaders::none(),
                &routes,
                Upstream {
                    addr: upstream,
                    host: Some("127.0.0.1".to_string()),
                    tls: false,
                },
            )
            .unwrap();
            let gateway = gateway.with_telemetry(EdgeTracer::noop().with_propagation_check(check));
            let addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = addr_listener.local_addr().unwrap();
            let (shutdown, rx) = watch::channel(false);
            tokio::spawn(gateway.serve_listener(addr_listener, rx));
            assert!(wait_until_listening(addr, Duration::from_secs(5)).await);

            for head in [
                "GET /users/1 HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
                "GET /users/2 HTTP/1.1\r\nHost: localhost\r\n\
                 traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\r\n\
                 tracestate: vendor=abc\r\nconnection: close\r\n\r\n",
            ] {
                let resp = request(addr, head).await;
                assert!(resp.contains("200"), "{resp}");
            }
            let tracestates: Vec<Option<String>> = seen
                .lock()
                .unwrap()
                .iter()
                .map(|head| {
                    head.lines()
                        .find_map(|l| l.strip_prefix("tracestate:"))
                        .map(|v| v.trim().to_string())
                })
                .collect();
            let want = match check {
                true => [Some("encore=r"), Some("encore=r,vendor=abc")],
                false => [None, Some("vendor=abc")],
            };
            assert_eq!(
                tracestates,
                want.map(|t| t.map(str::to_string)),
                "check {check}"
            );
            let _ = shutdown.send(true);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn at_ratio_zero_the_service_is_told_the_trace_is_unsampled() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown, spans) = start_traced_gateway(upstream, 0.0).await;

        let resp = request(
            addr,
            "GET /users/42 HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "{resp}");
        let head = seen.lock().unwrap().first().cloned().unwrap();
        assert!(traceparent_of(&head).ends_with("-00"), "{head}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(spans.items().is_empty());
        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn what_the_gateway_answers_is_its_alone_with_headers_and_no_payloads() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let upstream = spawn_recording_upstream(seen.clone()).await;
        let (addr, shutdown, spans) = start_traced_gateway(upstream, 1.0).await;

        let allowed = request(
            addr,
            "OPTIONS /users/1 HTTP/1.1\r\nHost: localhost\r\n\
             Origin: https://allowed.example.com\r\n\
             Access-Control-Request-Method: GET\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(allowed.contains("200"), "{allowed}");
        let denied = request(
            addr,
            "OPTIONS /users/1 HTTP/1.1\r\nHost: localhost\r\n\
             Origin: https://evil.example.com\r\n\
             Access-Control-Request-Method: GET\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(denied.contains("200"), "{denied}");
        let missing = request(
            addr,
            "POST /nope HTTP/1.1\r\nHost: localhost\r\ncontent-length: 2\r\n\
             connection: close\r\n\r\nhi",
        )
        .await;
        assert!(missing.contains("404"), "{missing}");
        let not_allowed = request(
            addr,
            "DELETE /users/1 HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(not_allowed.contains("405"), "{not_allowed}");

        let got = exactly(&spans, 3).await;
        assert!(seen.lock().unwrap().is_empty(), "never forwarded");
        let error_types: Vec<_> = got.iter().map(|s| attr(s, "error.type")).collect();
        assert!(error_types.contains(&Some("cors_rejected")), "{got:?}");
        assert!(error_types.contains(&Some("route_not_found")), "{got:?}");
        assert!(error_types.contains(&Some("method_not_allowed")), "{got:?}");
        for span in &got {
            assert_eq!(span.kind, edge::testing::SERVER);
            assert_eq!(spans.service_of(span).as_deref(), Some("api"));
            assert!(has_headers(span), "{span:?}");
        }
        assert!(spans.logs().is_empty(), "{:?}", spans.logs());
        let _ = shutdown.send(true);
    }

    /// An upstream answering each connection's first request, keeping the
    /// connection, and closing it on the second without an answer: the
    /// run proxy retries a request it sent on a reused connection.
    async fn spawn_one_request_upstream() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    if stream.read(&mut buf).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let resp = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.read(&mut buf).await;
                });
            }
        });
        addr
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retried_request_has_one_server_span_a_client_span_per_attempt_and_its_payloads_once()
    {
        let upstream = spawn_one_request_upstream().await;
        let (addr, shutdown, spans) = start_traced_gateway(upstream, 1.0).await;
        for _ in 0..2 {
            // Kept alive, so the upstream connection is too.
            let mut conn = TcpStream::connect(addr).await.unwrap();
            conn.write_all(b"GET /users/1 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let mut resp = Vec::new();
            let mut buf = [0u8; 1024];
            while !resp.ends_with(b"ok") {
                let n = conn.read(&mut buf).await.unwrap();
                assert!(n > 0, "{}", String::from_utf8_lossy(&resp));
                resp.extend_from_slice(&buf[..n]);
            }
            let resp = String::from_utf8_lossy(&resp);
            assert!(resp.contains("200"), "{resp}");
        }
        // The gateway's two and their requests on; the proxy's: the first,
        // one attempt; the second, its reused connection closed, then a retry
        // on a new one.
        let got = exactly(&spans, 9).await;
        let servers: Vec<_> = got
            .iter()
            .filter(|s| {
                s.kind == edge::testing::SERVER && spans.service_of(s).as_deref() == Some("users")
            })
            .collect();
        assert_eq!(servers.len(), 2, "{got:?}");
        for span in &servers {
            assert_eq!(status_code_of(span), Some(200));
        }
        let second = servers
            .iter()
            .max_by_key(|s| s.start_time_unix_nano)
            .unwrap();
        let attempts: Vec<_> = clients(&got)
            .into_iter()
            .filter(|c| c.parent_span_id == second.span_id)
            .collect();
        let [failed, retried] = attempts[..] else {
            panic!("{got:?}")
        };
        assert!(attr(failed, "error.type").is_some(), "{failed:?}");
        assert!(is_error(failed));
        assert_eq!(
            encore_telemetry::testing::i64_attr(failed, "http.request.resend_count"),
            None
        );
        assert_eq!(
            encore_telemetry::testing::i64_attr(retried, "http.request.resend_count"),
            Some(1)
        );
        assert_eq!(status_code_of(retried), Some(200));
        assert!(!is_error(retried));
        // Each response's body once, on the proxy's span.
        assert_eq!(payloads(&spans, "users"), (0, 2, true));
        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unreachable_run_proxy_is_an_error_the_gateway_records() {
        // No server can listen on port zero; binding it assigns a nonzero port.
        let upstream = "127.0.0.1:0".parse().unwrap();
        let (addr, shutdown, spans) = start_traced_gateway_alone(upstream, 1.0).await;

        let resp = request(
            addr,
            "GET /users/1 HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("502"), "{resp}");
        let got = exactly(&spans, 2).await;
        let span = server(&got);
        assert_eq!(span.name, "GET /users/{id}");
        assert_eq!(spans.service_of(span).as_deref(), Some("api"));
        // The OS-specific connect error must be recorded on both spans.
        let error = attr(span, "error.type").expect("failed connection has an error type");
        assert!(is_error(span));
        let [client] = clients(&got)[..] else {
            panic!("{got:?}")
        };
        assert_eq!(client.parent_span_id, span.span_id);
        assert_eq!(attr(client, "error.type"), Some(error));
        assert_eq!(status_code_of(client), None);
        assert!(is_error(client));
        assert!(spans.logs().is_empty());
        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_5xx_from_the_service_is_an_error_of_every_span() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let resp = "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\n\
                        connection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
        let (addr, shutdown, spans) = start_traced_gateway(upstream, 1.0).await;

        let resp = request(
            addr,
            "GET /users/1 HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("503"), "{resp}");
        let got = exactly(&spans, 4).await;
        for span in &got {
            assert_eq!(status_code_of(span), Some(503));
            assert_eq!(attr(span, "error.type"), Some("503"));
            assert!(is_error(span));
        }
        let _ = shutdown.send(true);
    }

    // --- the run proxy ---

    /// Resolves every service to one upstream.
    struct OneUpstream(SocketAddr);

    #[async_trait]
    impl encore_runtime_proxy::UpstreamResolver for OneUpstream {
        async fn resolve(
            &self,
            _service: &str,
        ) -> Result<encore_runtime_proxy::Upstream, encore_runtime_proxy::ResolveError> {
            Ok(encore_runtime_proxy::Upstream {
                addr: self.0,
                host: Some("127.0.0.1".to_string()),
                tls: false,
                started: false,
            })
        }
    }

    /// Starts each service it resolves, taking a while.
    struct Starting(SocketAddr);

    #[async_trait]
    impl encore_runtime_proxy::UpstreamResolver for Starting {
        async fn resolve(
            &self,
            _service: &str,
        ) -> Result<encore_runtime_proxy::Upstream, encore_runtime_proxy::ResolveError> {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(encore_runtime_proxy::Upstream {
                addr: self.0,
                host: Some("127.0.0.1".to_string()),
                tls: false,
                started: true,
            })
        }
    }

    /// A request held while its service starts has the hold under the run
    /// proxy's span of it, under the service.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hold_for_a_starting_service_is_under_the_run_proxys_span() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = spawn_recording_upstream(seen).await;
        let (tracer, spans) = edge::testing::tracer(1.0);
        let tracer = tracer.with_routes(EndpointRoutes::new([("users", &[][..])]));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let (_stop, stopped) = watch::channel(false);
        let proxy = encore_runtime_proxy::Proxy::new(Arc::new(Starting(service)))
            .with_tracer(Arc::new(tracer));
        tokio::spawn(proxy.serve_listener(listener, stopped));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        let resp = request(
            proxy_addr,
            "GET /users/1 HTTP/1.1\r\nHost: 127.0.0.1\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.contains("200"), "{resp}");
        let got = exactly(&spans, 3).await;
        let hop = server(&got);
        let held = got
            .iter()
            .find(|s| s.name == "encore.service.start")
            .expect("a hold");
        assert_eq!(held.parent_span_id, hop.span_id);
        for span in [hop, held] {
            assert_eq!(spans.service_of(span).as_deref(), Some("users"));
        }
    }

    /// A call between services through the run proxy: its span, under the
    /// service called, and its request to it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_run_proxy_records_a_call_under_the_service_called() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let service = spawn_recording_upstream(seen.clone()).await;
        let (tracer, spans) = edge::testing::tracer(1.0);
        let tracer = tracer.with_routes(EndpointRoutes::new([("billing", &[][..])]));
        let proxy_addr = start_run_proxy(service, tracer, false).await;
        let caller = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let resp = request(
            proxy_addr,
            &format!(
                "POST /billing/charge HTTP/1.1\r\nHost: 127.0.0.1\r\ncontent-length: 0\r\n\
                 traceparent: {caller}\r\nconnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.contains("200"), "{resp}");
        let got = exactly(&spans, 2).await;
        let call = server(&got);
        assert_eq!(call.name, "POST");
        assert_eq!(spans.service_of(call).as_deref(), Some("billing"));
        assert_eq!(hex(&call.parent_span_id), "00f067aa0ba902b7");
        let [to_service] = clients(&got)[..] else {
            panic!("{got:?}")
        };
        assert_eq!(to_service.name, "POST");
        assert_eq!(to_service.parent_span_id, call.span_id);
        assert_eq!(spans.service_of(to_service).as_deref(), Some("billing"));
        assert_eq!(
            attr(to_service, "url.full"),
            Some(format!("http://{service}/charge").as_str())
        );
        assert_eq!(spans.scope_of(call), "encore.runtime");
        assert_eq!(spans.scope_of(to_service), "encore.runtime");
        let head = seen.lock().unwrap().remove(0);
        assert_eq!(
            traceparent_of(&head),
            format!(
                "00-{}-{}-01",
                hex(&to_service.trace_id),
                hex(&to_service.span_id)
            )
        );
    }

    mod grpc_web;
    mod middleware;
}
