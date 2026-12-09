//! The Encore runtime reverse proxy.
//!
//! [`Proxy`] sits on a listen address and forwards each request to a hosted
//! service. It is built on [`pingora`], mirroring the production gateway's
//! `ProxyHttp` implementation, but it performs no auth, CORS, or call-metadata
//! rewriting — it only routes and forwards.
//!
//! A request names its target service one of two ways:
//!
//! - The [`SERVICE_HEADER`] header, when present, names the service directly
//!   and the path is forwarded **unchanged**. This lets a caller address a
//!   service without reshaping its URLs — useful when the path is fixed by
//!   something else (a gRPC method, a webhook the sender controls) or when the
//!   caller already knows which service it wants.
//! - Otherwise the **first path segment** names it: `/foo/bar` routes to service
//!   `foo` with the remaining path `/bar`, which is what the upstream sees.
//!
//! A request with neither — no header and no leading path segment (e.g. `/`) —
//! is rejected with 404; a header that is present but unusable is a 400.
//!
//! Resolving that service name to a live address is the pluggable seam: an
//! [`UpstreamResolver`] maps the name to an [`Upstream`], starting the service
//! on demand if it isn't running yet and blocking until it accepts connections.
//! A caller implements it (for example, a local-run controller that owns the
//! service processes) so the proxy can trigger on-demand startup without knowing
//! anything about process management.
//!
//! The listener speaks both HTTP/1.1 and cleartext HTTP/2 (h2c), and each hop
//! keeps the protocol the client chose — see [`Proxy::serve`] and
//! `upstream_peer` for why gRPC depends on both halves of that.
//!
//! A proxy serving an app port ([`Proxy::with_app`]) hands what
//! [`SERVICE_HEADER`] does not address to its [`AppRouter`] first, which may
//! name a service (by the name in the request's host, its path and `Host`
//! kept), [`Forward`] the request whole to another server — a gateway's, a
//! frontend's dev server — or answer it itself. A forwarded request is none
//! of a service's: it is not in the request feed, has no span, and is not
//! marked for the propagation check; a redirect from a server whose path
//! segment was taken off is given it back.
//!
//! A proxy made [`for_service`](Proxy::for_service) routes differently: every
//! request goes to that one service, with its path and `Host` as they came. It
//! is how a listener is handed to a service whole — locally, a gateway's
//! listener to the Gateway Program serving it, started on demand like any
//! service.
//!
//! The proxy hosts every service, so it is the hop handing each request to
//! its service, whether a gateway forwards it or a service calls another:
//! a [`CallTracer`] records its span when the proxy has one, once the
//! service is resolved, under that service, with a span for each attempt to
//! send it to the service; the service is sent that attempt's context.
//! Without one, `traceparent` passes through unchanged.
//!
//! A proxy served on two listeners ([`Proxy::serve_listeners`]) tells the
//! calls between services, on the one service discovery names, from the
//! requests that come from outside the app, on the other — the app port:
//! a browser's, a client's, a test's. Those start their request's context,
//! as at a container's entry gateway: the span the [`CallTracer`] starts for
//! one decides its sampling ([`CallTracer::start_entry`]), and the
//! propagation check does not judge it. A call is never a cron job's run,
//! which comes from outside the app: the headers that would say it is one
//! are removed from what the calls listener takes. A proxy served on one
//! listener takes every request as a call.
//!
//! With the propagation check on ([`Proxy::with_propagation_check`],
//! `encore_gateway` ADR 0003), every request the proxy hands a service is
//! marked in its `tracestate`, and every call between services it takes is
//! judged by the mark of the request it was made for: a gateway's carries
//! the gateway's. A call that lost its request's context goes on as any
//! other; it is warned about, deduplicated, reported as a
//! [`ProxyRequestEvent::PropagationBroken`], counted by the [`CallTracer`],
//! and its span has the verdict.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use encore_reqauth::platform;
use encore_telemetry::propagation::{self, Reporter, Verdict};
use http::Uri;
use pingora::apps::HttpServerOptions;
use pingora::protocols::ALPN;
use pingora::protocols::http::error_resp;
use pingora::proxy::{FailToProxy, HttpProxy, ProxyHttp, Session, http_proxy};
use pingora::server::configuration::{Opt, ServerConf};
use pingora::upstreams::peer::{HttpPeer, Peer as _};
use pingora::{ErrorSource, ErrorType, OrErr};
use tokio::sync::{mpsc, oneshot, watch};

/// An observation the proxy emits about a request passing through it. The proxy
/// is the tracing-independent **spine** of the request feed: every request it
/// routes produces a `Started` then an `Ended`, regardless of whether the
/// service is traced. A consumer correlates these with traces (by `trace_id`)
/// to enrich them.
#[derive(Debug, Clone)]
pub enum ProxyRequestEvent {
    /// A request entered the proxy and was routed to `service`.
    Started {
        id: u64,
        /// The W3C trace id (hex) of the request's `traceparent`, which a
        /// call's span continues; empty without a valid one.
        trace_id: String,
        /// The span (hex) the request's `traceparent` named: the gateway's span
        /// of the request it sent, or the calling service's. Empty without a
        /// valid `traceparent`.
        span_id: String,
        /// The span (hex) the incoming `traceparent` named as its parent — the
        /// caller, when another service of the run made this request; the
        /// same as `span_id`, since the proxy is not a hop of its own. Empty
        /// when the request carried no `traceparent`.
        parent_span_id: String,
        method: String,
        /// The full incoming request path (including the service segment).
        path: String,
        service: String,
        /// Whether the request is a cron job's run: one from this machine
        /// with the headers the platform sends a run with, as `encore cron
        /// run` sends it.
        cron: bool,
        /// The test the request is made for, as the Request Context field
        /// `encore-test` it carries says, in a field's wire form: what a
        /// test session's requests carry. Empty without one.
        test: String,
    },
    /// The request completed with `status` after `duration_ms`.
    Ended {
        id: u64,
        status: u16,
        duration_ms: u64,
        /// How much of `duration_ms` was spent waiting for the upstream to be
        /// resolved — which is the service starting, when it was cold.
        held_ms: u64,
        error: bool,
    },
    /// Calls between services that lost the context of the request they were
    /// made for, as the propagation check judged them: the first from
    /// `caller` to `path` on `callee` with a verdict, then at most one report
    /// every ten minutes, counting the calls since. Only with the check on.
    PropagationBroken {
        /// The request this report is about, the last of the `count`.
        id: u64,
        verdict: Verdict,
        callee: String,
        /// What the call's `x-encore-meta-caller` named, if anything.
        caller: Option<String>,
        method: String,
        /// The path within `callee`.
        path: String,
        /// The trace id (hex) of the call's `traceparent`; empty without one.
        trace_id: String,
        /// How many such calls this report counts, this one included.
        count: u64,
    },
}

/// A live upstream a request can be forwarded to.
#[derive(Clone, Debug)]
pub struct Upstream {
    /// The socket address to dial (e.g. `127.0.0.1:<port>` for a local run).
    pub addr: SocketAddr,
    /// The value to use for the `Host` header / TLS SNI. Defaults to the
    /// address when `None`.
    pub host: Option<String>,
    /// Whether to connect over TLS. Always `false` for local runs.
    pub tls: bool,
    /// Whether resolving it started the service: the request was held for
    /// the start.
    pub started: bool,
}

/// Why a service's upstream could not be resolved.
///
/// `Clone` so a single resolution result can be handed to several callers that
/// were waiting on the same on-demand startup.
#[derive(Clone, Debug, thiserror::Error)]
pub enum ResolveError {
    /// No service with this name exists in the application.
    #[error("unknown service: {0}")]
    UnknownService(String),
    /// The service's process failed to start. `detail` carries the underlying
    /// cause (e.g. a failed infrastructure dependency) so the failure is
    /// actionable rather than opaque.
    #[error("service {service} failed to start: {detail}")]
    StartFailed { service: String, detail: String },
    /// Something else already served where the service's process was to
    /// listen, so it was not started; `detail` says where. Its next start is
    /// on another address.
    #[error("service {service} failed to start: {detail}")]
    AddressTaken { service: String, detail: String },
    /// The service did not begin accepting connections in time.
    #[error("service {0} not ready within timeout")]
    Timeout(String),
    /// The run is shutting down and can no longer start services.
    #[error("run is shutting down")]
    Shutdown,
}

impl ResolveError {
    /// Whether resolving tried to start the service: a request was held for
    /// the start.
    pub fn started(&self) -> bool {
        matches!(
            self,
            Self::StartFailed { .. } | Self::AddressTaken { .. } | Self::Timeout(_)
        )
    }

    /// Its `error.type`.
    pub fn error_type(&self) -> &'static str {
        match self {
            Self::UnknownService(_) => "unknown_service",
            Self::StartFailed { .. } => "start_failed",
            Self::AddressTaken { .. } => "address_taken",
            Self::Timeout(_) => "timeout",
            Self::Shutdown => "shutdown",
        }
    }
}

/// Why the proxy server could not be served.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    /// Pingora rejected the default server configuration.
    #[error("invalid pingora server configuration: {0}")]
    Config(String),
    /// The listener handed to [`Proxy::serve_listener`] could not be taken
    /// over.
    #[error("take over the proxy's listener: {0}")]
    Listener(#[source] std::io::Error),
}

/// Resolves a service name to a live [`Upstream`], starting the service on
/// demand if necessary.
///
/// Implementations block until the service is accepting connections, so the
/// proxy can forward the triggering request immediately.
#[async_trait]
pub trait UpstreamResolver: Send + Sync + 'static {
    /// Ensure `service` is running and accepting connections, returning where to
    /// reach it.
    async fn resolve(&self, service: &str) -> Result<Upstream, ResolveError>;

    /// Like [`resolve`](Self::resolve), on behalf of the request with this id
    /// (the `id` of its [`ProxyRequestEvent`]s). A resolver that starts services
    /// can use it to say which request a start was for.
    async fn resolve_for(&self, service: &str, request_id: u64) -> Result<Upstream, ResolveError> {
        let _ = request_id;
        self.resolve(service).await
    }
}

/// What a [`CallTracer`] is given of a call.
pub use pingora::http::RequestHeader;
/// What a [`CallSpan`] is given of a call's response.
pub use pingora::http::ResponseHeader;

/// Records the span of each request the proxy forwards.
pub trait CallTracer: Send + Sync + 'static {
    /// Starts the span of `req`, a request for `path` within `service`,
    /// received at `received` from `client` (the peer's address). None
    /// records nothing, and the request's `traceparent` passes through.
    fn start(
        &self,
        req: &RequestHeader,
        service: &str,
        path: &str,
        client: Option<IpAddr>,
        received: SystemTime,
    ) -> Option<Box<dyn CallSpan>>;

    /// Like [`start`](Self::start), for a request from outside the app
    /// rather than a call between its services: one whose sampling is
    /// decided here, as an entry gateway decides it, whatever its
    /// `traceparent` says. Starts it as a call by default.
    fn start_entry(
        &self,
        req: &RequestHeader,
        service: &str,
        path: &str,
        client: Option<IpAddr>,
        received: SystemTime,
    ) -> Option<Box<dyn CallSpan>> {
        self.start(req, service, path, client, received)
    }

    /// Counts a call to `callee` that lost its request's context, as
    /// `verdict` says. Only with the propagation check on.
    fn count_broken(&self, verdict: Verdict, callee: &str) {
        let _ = (verdict, callee);
    }
}

/// A call's span, from [`CallTracer::start`].
pub trait CallSpan: Send + Sync {
    /// The span's trace id, hex.
    fn trace_id(&self) -> String;

    /// Sets the open attempt's context, else the span's, on the request sent
    /// to the service.
    fn inject(&self, upstream: &mut RequestHeader) -> pingora::Result<()>;

    /// Runs `f` with the span current, so the log lines it writes carry it.
    fn in_scope(&self, f: &mut dyn FnMut());

    /// Captures `chunk`, the next of the call's request body.
    fn request_body(&mut self, chunk: &[u8]);

    /// Captures `chunk`, the next of the response body sent.
    fn response_body(&mut self, chunk: &[u8]);

    /// Records the end of the exchange: `resp`, the response sent if any,
    /// and the bodies captured.
    fn record_exchange(&mut self, resp: Option<&ResponseHeader>);

    /// Reads `trailers`, the response's trailers sent. Reads nothing by
    /// default.
    fn response_trailers(&mut self, trailers: &http::HeaderMap) {
        let _ = trailers;
    }

    /// Starts the span of the next attempt to send the call to `service`:
    /// `method` to `authority` (`host[:port]`), over TLS when `tls`, for
    /// `path_and_query`. Ends the previous attempt's, if open.
    fn start_upstream(
        &mut self,
        method: &str,
        service: &str,
        tls: bool,
        authority: &str,
        path_and_query: &str,
    );

    /// Records the service's response to the open attempt: its status, and
    /// its headers, which say how its body is recorded.
    fn upstream_response(&mut self, resp: &ResponseHeader);

    /// Ends the open attempt's span, failed with `failure` if any.
    fn end_upstream(&mut self, failure: Option<&pingora::Error>);

    /// Ends the span with the response's `status` (0: none was sent) and the
    /// error the call failed with, if any.
    fn end(self: Box<Self>, status: u16, failure: Option<&pingora::Error>);

    /// Records how the call carried its request's context. Only with the
    /// propagation check on.
    fn propagation(&mut self, verdict: Verdict) {
        let _ = verdict;
    }

    /// Records that the request was held from `from` to `to` while its
    /// service started, or failed to as `failure`: a span under this one.
    /// Records nothing by default.
    fn held(&self, from: SystemTime, to: SystemTime, failure: Option<&ResolveError>) {
        let _ = (from, to, failure);
    }
}

/// The call metadata header naming a call's caller, which a broken call's
/// report names.
const CALLER_HEADER: &str = "x-encore-meta-caller";

/// A request's `tracestate`: its every `tracestate` header, joined, as W3C
/// Trace Context has them read; none without one.
fn tracestate_of(headers: &http::HeaderMap) -> Option<String> {
    let values: Vec<&str> = headers
        .get_all("tracestate")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    (!values.is_empty()).then(|| values.join(","))
}

/// Whether a request carries any Request Context field.
/// The prefix of a call's metadata: its caller, its user, its Request
/// Context.
const META_PREFIX: &str = "x-encore-meta-";

/// Sends `req` on to `path`, when routing took a segment off its own (path
/// routing's `/<service>`, a forward's prefix); otherwise its URI is left as
/// it came. An HTTP/2 request's host is its URI's authority (`:authority`),
/// with no `Host`, and its upstream request is HTTP/2 too, taking its
/// `:authority` from that URI, so a URI rebuilt as a bare path would reach
/// the upstream with no host at all, which an HTTP/2 server resets.
///
/// `host_set` is that the proxy set the request's `Host` itself: the
/// upstream's, not the client's. Its URI then loses any authority, which
/// would differ from that `Host` (pingora refuses the two differing), and
/// pingora takes `:authority` from the `Host`. An HTTP/1.1 request's URI has
/// no authority, and its upstream request is written with its path alone.
fn retarget(req: &mut RequestHeader, path: Option<&str>, host_set: bool) -> pingora::Result<()> {
    let drop_authority = host_set && req.uri.authority().is_some();
    let target = match path {
        Some(path) => path.to_string(),
        None if drop_authority => req
            .uri
            .path_and_query()
            .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string()),
        None => return Ok(()),
    };
    let uri: Uri = target.parse().or_err(
        ErrorType::InternalError,
        "rewritten path is not a valid uri",
    )?;
    req.set_uri(uri);
    Ok(())
}

/// Whether the request came from a process on this machine: over loopback,
/// over a unix socket, or to one of the machine's own addresses from that
/// same address — which is how the gateways and services reach the proxy
/// when `--listen` names a host address rather than loopback.
fn from_this_machine(session: &Session) -> bool {
    let Some(client) = session.client_addr() else {
        return false;
    };
    let Some(client) = client.as_inet() else {
        return true;
    };
    let server = session.server_addr().and_then(|s| s.as_inet());
    same_machine(client.ip(), server.map(|s| s.ip()))
}

/// Whether a connection from `client` to the proxy listening at `server`
/// came from this machine: loopback, or a connection to one of the
/// machine's own addresses, whose peer is then that address too.
fn same_machine(client: std::net::IpAddr, server: Option<std::net::IpAddr>) -> bool {
    client.is_loopback() || server == Some(client)
}

/// Removes every call-metadata header from `req`, the headers that say it
/// is a cron job's run, and any of Encore's spelled with `_` for `-`, which
/// an app served through WSGI reads as the same header.
fn strip_meta(req: &mut RequestHeader) {
    let names: Vec<String> = req
        .headers
        .keys()
        .map(|k| k.as_str())
        .filter(|k| {
            k.starts_with(META_PREFIX)
                || platform::is_cron_header(k)
                || encore_reqauth::is_underscored_encore_header(k)
        })
        .map(str::to_string)
        .collect();
    for name in names {
        req.remove_header(&name);
    }
}

/// Removes the headers that say `req` is a cron job's run, and any of
/// Encore's spelled with `_` for `-`, which an app served through WSGI reads
/// as the same header.
fn strip_cron(req: &mut RequestHeader) {
    let names: Vec<String> = req
        .headers
        .keys()
        .map(|k| k.as_str())
        .filter(|k| platform::is_cron_header(k) || encore_reqauth::is_underscored_encore_header(k))
        .map(str::to_string)
        .collect();
    for name in names {
        req.remove_header(&name);
    }
}

/// Whether `headers` say the request is a cron job's run.
fn is_cron_run(headers: &http::HeaderMap) -> bool {
    headers.keys().any(|k| platform::is_cron_header(k.as_str()))
}

#[cfg(test)]
mod strip_meta_tests {
    use super::*;

    #[test]
    fn a_clients_call_metadata_is_removed_and_the_rest_kept() {
        let mut req = RequestHeader::build("GET", b"/users/me", None).unwrap();
        req.insert_header("x-encore-meta-ctx-user", "e30").unwrap();
        req.insert_header("x-encore-meta-caller", "api:users.Get")
            .unwrap();
        req.insert_header("authorization", "Bearer t").unwrap();
        req.insert_header("x-encore-cron-execution", "1").unwrap();
        req.insert_header("x_encore_meta_ctx_user", "e30").unwrap();
        req.insert_header("x_encore-cron_execution", "1").unwrap();
        strip_meta(&mut req);
        assert!(req.headers.get("x-encore-meta-ctx-user").is_none());
        assert!(req.headers.get("x-encore-meta-caller").is_none());
        assert!(req.headers.get("x-encore-cron-execution").is_none());
        assert!(req.headers.get("x_encore_meta_ctx_user").is_none());
        assert!(req.headers.get("x_encore-cron_execution").is_none());
        assert_eq!(req.headers.get("authorization").unwrap(), "Bearer t");
    }

    #[test]
    fn a_peer_on_this_machine_is_told_apart_from_a_client() {
        let host = "192.168.1.5".parse().unwrap();
        let other = "192.168.1.9".parse().unwrap();
        // `--listen 192.168.1.5`: the gateways and services connect from it.
        assert!(same_machine(host, Some(host)));
        assert!(same_machine("127.0.0.1".parse().unwrap(), Some(host)));
        assert!(same_machine("::1".parse().unwrap(), None));
        // Another machine on the network.
        assert!(!same_machine(other, Some(host)));
        assert!(!same_machine(other, None));
    }
}

fn carries_context(headers: &http::HeaderMap) -> bool {
    headers
        .keys()
        .any(|name| propagation::is_context_header(name.as_str()))
}

/// A request on the app port, as an [`AppRouter`] is asked to route it.
#[derive(Clone, Debug, Default)]
pub struct AppRequest {
    /// The host it was sent to, with its port: its `Host`, or for HTTP/2 its
    /// `:authority`. None without either.
    pub host: Option<String>,
    /// Its path, without the query.
    pub path: String,
    /// Its `Accept`, its values joined; empty without one.
    pub accept: String,
}

/// What the app port does with a request not addressed to a service by
/// [`SERVICE_HEADER`], as its [`AppRouter`] says.
pub enum AppRoute {
    /// Hand it to a service, as the proxy does any request: `name`, sent
    /// `path`. Its `Host` is kept when `keep_host`, rather than set to the
    /// service's address.
    Service {
        name: String,
        path: String,
        keep_host: bool,
    },
    /// Send it to another server whole: a gateway's, a frontend's.
    Forward(Forward),
    /// Answer it here.
    Respond(AppResponse),
}

/// A request sent to another server: none of a service's handling — no
/// request feed, no span, no propagation mark — and its `Host` as it came.
pub struct Forward {
    /// What it goes to, for what goes wrong.
    pub name: String,
    pub target: Arc<dyn ForwardTarget>,
    /// The path it is sent; the request's query is added to it.
    pub path: String,
    /// The path segment taken off (`/api`), which a redirect's relative
    /// `Location` is given back. None when the path is sent as it came.
    pub prefix: Option<String>,
}

/// A response the app port answers with itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
}

/// Where a [`Forward`] goes.
#[async_trait]
pub trait ForwardTarget: Send + Sync {
    /// The addresses to send the request to, tried in order until one
    /// connects. `unreachable` is the port the last answer gave, where none
    /// could be connected to: what listened there has gone. An error says
    /// why there is nothing to send it to, as a `502`'s body.
    async fn resolve(&self, unreachable: Option<u16>) -> Result<Vec<SocketAddr>, String>;

    /// Counts the request in, for as long as the value returned is kept.
    fn open(&self) -> Box<dyn Send + Sync> {
        Box::new(())
    }

    /// Hears of an error response the server sent: its status, and the
    /// start of its body.
    fn refused(&self, status: u16, body: &[u8]) {
        let _ = (status, body);
    }
}

/// Routes the requests on the app port that [`SERVICE_HEADER`] does not
/// address to a service: by the name in their host, or in their path's first
/// segment (workspace ADR 0008).
#[async_trait]
pub trait AppRouter: Send + Sync + 'static {
    async fn route(&self, req: &AppRequest) -> AppRoute;
}

/// The host a request was sent to: its `:authority`, else its `Host`.
fn request_host(req: &RequestHeader) -> Option<String> {
    if let Some(authority) = req.uri.authority() {
        return Some(authority.as_str().to_string());
    }
    req.headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// A request's `Accept`, its values joined.
fn accept_of(req: &RequestHeader) -> String {
    let values: Vec<&str> = req
        .headers
        .get_all(http::header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    values.join(",")
}

/// `location`, a redirect's from a server whose path the app port took
/// `prefix` off, pointing where the client reaches it: under `prefix` again.
/// A path is given it, and so is a URL on `host`, the one the request was
/// sent to; any other URL is left as it is.
pub fn location_under(location: &str, prefix: &str, host: Option<&str>) -> String {
    if location.starts_with('/') && !location.starts_with("//") {
        return format!("{prefix}{location}");
    }
    let Some(host) = host else {
        return location.to_string();
    };
    for scheme in ["http://", "https://"] {
        let Some(rest) = location.strip_prefix(scheme) else {
            continue;
        };
        let (authority, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
        if !authority.eq_ignore_ascii_case(host) {
            return location.to_string();
        }
        let path = match path.starts_with('/') {
            true => path.to_string(),
            false => format!("/{path}"),
        };
        return format!("{scheme}{authority}{prefix}{path}");
    }
    location.to_string()
}

/// A [`Forward`] as one request's handling keeps it.
struct Forwarding {
    target: Arc<dyn ForwardTarget>,
    name: String,
    path: String,
    prefix: Option<String>,
    /// The host the request was sent to, which a redirect to it names.
    host: Option<String>,
    /// The addresses resolved, and the next to try.
    addrs: Vec<SocketAddr>,
    next: usize,
    /// The port none of `addrs` could be connected at, once it has been
    /// resolved again for it.
    unreachable: Option<u16>,
    /// Counts the request in while it is kept.
    _open: Box<dyn Send + Sync>,
    /// The status of the response, once there is one.
    status: u16,
    /// Whether an error response has been reported to the target.
    reported: bool,
}

/// A reverse proxy that routes requests to hosted services — by the
/// [`SERVICE_HEADER`] header when present, otherwise by their first path
/// segment — starting them on demand via its [`UpstreamResolver`].
pub struct Proxy<R: UpstreamResolver> {
    resolver: Arc<R>,
    /// Where to report request observations, if anyone is listening.
    events: Option<mpsc::Sender<ProxyRequestEvent>>,
    /// How many observations were dropped because `events` was full.
    dropped: AtomicU64,
    /// Monotonic per-request id source.
    counter: AtomicU64,
    /// Records calls between services; none records nothing.
    tracer: Option<Arc<dyn CallTracer>>,
    /// With the propagation check on: when a broken call is reported.
    propagation: Option<Reporter>,
    /// The one service every request goes to, if it was made
    /// [`for_service`](Self::for_service).
    target: Option<String>,
    /// Routes what [`SERVICE_HEADER`] does not, when it serves an app port
    /// ([`with_app`](Self::with_app)).
    app: Option<Arc<dyn AppRouter>>,
    /// Where the calls between services arrive, when they have a listener of
    /// their own ([`serve_listeners`](Self::serve_listeners)): what arrives
    /// anywhere else comes from outside the app. None when every request is
    /// taken as a call.
    calls: Option<SocketAddr>,
}

/// Per-request proxy state.
pub struct ProxyCtx {
    /// The `Host` header to set on the upstream request.
    upstream_host: Option<String>,
    /// The rewritten path-and-query to forward (the service segment stripped);
    /// None sends the request on with its URI as it came.
    upstream_path: Option<String>,
    /// This request's id, allocated in `new_ctx`.
    id: u64,
    /// The trace id and span id (hex) of the request's `traceparent`; empty
    /// without one.
    trace_id: String,
    span_id: String,
    /// The span the incoming `traceparent` named, if there was one.
    parent_span_id: String,
    /// How long the upstream took to resolve.
    held_ms: u64,
    /// When the request entered the proxy, for latency.
    start: Instant,
    /// When the request entered the proxy, which its span starts at.
    received: SystemTime,
    /// The span of a call between services.
    span: Option<Box<dyn CallSpan>>,
    method: String,
    /// The full incoming path.
    path: String,
    service: String,
    /// Whether a `Started` event has been reported (so `logging` only reports
    /// an `Ended` for a request whose start was).
    started: bool,
    /// Whether the request is a cron job's run.
    cron: bool,
    /// The value of the request's `encore-test` field, if it has one.
    test: String,
    /// The service the app port's router named, the path to send it, and
    /// whether its `Host` is kept.
    routed: Option<(String, String, bool)>,
    /// The request is sent to another server whole, as the app port's
    /// router said.
    forward: Option<Forwarding>,
    /// Why there is nothing to send the request to, said in its error
    /// response.
    failure: Option<String>,
    /// Whether the request came from outside the app, rather than being a
    /// call between its services: it arrived on a listener other than the
    /// calls'. Never with no calls listener.
    entry: bool,
}

/// The trace id and parent span id (hex) of a valid W3C `traceparent`.
fn parse_traceparent(value: &str) -> Option<(&str, &str)> {
    let mut parts = value.trim().split('-');
    let (version, trace_id, span_id, flags) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let is_hex = |s: &str, len: usize| {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let valid = version == "00"
        && parts.next().is_none()
        && is_hex(trace_id, 32)
        && is_hex(span_id, 16)
        && is_hex(flags, 2)
        && trace_id.bytes().any(|b| b != b'0')
        && span_id.bytes().any(|b| b != b'0');
    valid.then_some((trace_id, span_id))
}

/// The header naming the target service, overriding path-based routing.
///
/// Consumed by the proxy: it addresses the proxy rather than the service, so it
/// is removed before the request is forwarded.
pub const SERVICE_HEADER: &str = "x-encore-service";

/// Why a request could not be routed to a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteError {
    /// [`SERVICE_HEADER`] is present but unusable — empty, or not valid ASCII.
    ///
    /// A 400 rather than a quiet fall back to path routing: the client asked
    /// for header routing, and falling back would forward the request to
    /// whichever service the first path segment happens to name.
    BadHeader,
    /// Nothing to route on — no header, and no leading path segment.
    NoService,
}

impl RouteError {
    /// The HTTP status to reject the request with.
    pub fn status(self) -> u16 {
        match self {
            Self::BadHeader => 400,
            Self::NoService => 404,
        }
    }

    /// Why, for the response.
    pub fn message(self) -> &'static str {
        match self {
            Self::BadHeader => "x-encore-service header is empty or not valid ascii",
            Self::NoService => "request has no x-encore-service header and no service path segment",
        }
    }
}

/// Picks a request's target service and the path the upstream should see.
///
/// [`SERVICE_HEADER`] wins when present, and leaves the path untouched — the
/// caller has already addressed the service, so there is no segment to strip.
/// Without it the service comes from the leading path segment, which *is*
/// stripped.
///
/// This is how a service addresses another through a proxy: the local run's,
/// and a container gateway's egress endpoint.
pub fn route<'a>(
    service_header: Option<&'a http::HeaderValue>,
    path: &'a str,
) -> Result<(&'a str, &'a str), RouteError> {
    let Some(value) = service_header else {
        return split_service(path).ok_or(RouteError::NoService);
    };
    let service = value.to_str().map_err(|_| RouteError::BadHeader)?.trim();
    if service.is_empty() {
        return Err(RouteError::BadHeader);
    }
    Ok((service, path))
}

/// Splits a request path into the leading service segment and the remaining
/// path. `/foo/bar` -> `("foo", "/bar")`, `/foo` -> `("foo", "/")`. Returns
/// `None` when there is no leading segment (e.g. `/` or `//bar`).
fn split_service(path: &str) -> Option<(&str, &str)> {
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.find('/') {
        // `rest` keeps the leading slash, so `/foo/bar` -> ("foo", "/bar").
        Some(idx) => {
            let (service, rest) = trimmed.split_at(idx);
            if service.is_empty() {
                None
            } else {
                Some((service, rest))
            }
        }
        None => Some((trimmed, "/")),
    }
}

impl<R: UpstreamResolver> Proxy<R> {
    /// Builds a proxy that resolves upstreams (and starts services) through
    /// `resolver`, without reporting request observations.
    pub fn new(resolver: Arc<R>) -> Self {
        Self::build(resolver, None)
    }

    /// Like [`new`](Self::new), but reports each request it routes to `events`
    /// (for the run's request feed, and its count of the requests in each
    /// service). A request's `Started` and `Ended` wait for room on `events`,
    /// so a listener knows of every request in flight: one that stops taking
    /// them holds requests up, and `events` bounds what waits for it. A
    /// broken propagation, reported for the feed alone, is dropped and
    /// counted when `events` is full.
    pub fn new_with_events(resolver: Arc<R>, events: mpsc::Sender<ProxyRequestEvent>) -> Self {
        Self::build(resolver, Some(events))
    }

    fn build(resolver: Arc<R>, events: Option<mpsc::Sender<ProxyRequestEvent>>) -> Self {
        Self {
            resolver,
            events,
            dropped: AtomicU64::new(0),
            counter: AtomicU64::new(1),
            tracer: None,
            propagation: None,
            target: None,
            app: None,
            calls: None,
        }
    }

    /// Serves an app port: a request [`SERVICE_HEADER`] does not address to
    /// a service is routed by `router` — to a service, to another server
    /// whole, or answered — rather than by its first path segment alone.
    pub fn with_app(mut self, router: Arc<dyn AppRouter>) -> Self {
        self.app = Some(router);
        self
    }

    /// Sends every request to `service`, with its path and `Host` unchanged:
    /// whatever the request names, in [`SERVICE_HEADER`] or its first path
    /// segment, is not a route here. The service sees the request as the
    /// client sent it but for [`SERVICE_HEADER`], which is removed, as
    /// always, so no client can address the next hop with it.
    pub fn for_service(mut self, service: impl Into<String>) -> Self {
        self.target = Some(service.into());
        self
    }

    /// Records the calls between services it forwards with `tracer`.
    pub fn with_tracer(mut self, tracer: Arc<dyn CallTracer>) -> Self {
        self.tracer = Some(tracer);
        self
    }

    /// Marks the requests it hands services, and checks the calls between
    /// services for the mark (`encore_gateway` ADR 0003).
    pub fn with_propagation_check(mut self) -> Self {
        self.propagation = Some(Reporter::default());
        self
    }

    /// Whether `session` came from outside the app: on a listener other
    /// than the calls', when there is one.
    fn is_entry(&self, session: &Session) -> bool {
        let Some(calls) = self.calls else {
            return false;
        };
        session.server_addr().and_then(|a| a.as_inet()).copied() != Some(calls)
    }

    /// Whether the request in `ctx` came to the calls listener, as a call
    /// between services: never with no calls listener.
    fn is_call(&self, ctx: &ProxyCtx) -> bool {
        self.calls.is_some() && !ctx.entry
    }

    /// Judges `req`, a call between services to `path` on `callee`, by the
    /// mark of the request it was made for, and reports it if it lost its
    /// request's context. Nothing with the check off.
    fn check_call(&self, req: &RequestHeader, callee: &str, path: &str, ctx: &mut ProxyCtx) {
        let Some(reporter) = &self.propagation else {
            return;
        };
        let traceparent = req
            .headers
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_traceparent)
            .is_some();
        let verdict = propagation::classify(
            traceparent,
            tracestate_of(&req.headers).as_deref(),
            carries_context(&req.headers),
        );
        if let Some(span) = ctx.span.as_mut() {
            span.propagation(verdict);
        }
        if !verdict.is_broken() {
            return;
        }
        if let Some(tracer) = &self.tracer {
            tracer.count_broken(verdict, callee);
        }
        let caller = req
            .headers
            .get(CALLER_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let Some(count) = reporter.note(caller.as_deref(), callee, path, verdict, Instant::now())
        else {
            return;
        };
        let mut warn = || {
            tracing::warn!(
                callee = %callee,
                method = %req.method,
                path = %path,
                verdict = %verdict,
                count,
                caller = caller.as_deref(),
                "{}",
                verdict.explain(),
            )
        };
        match &ctx.span {
            Some(span) => span.in_scope(&mut warn),
            None => warn(),
        }
        if let Some(tx) = &self.events {
            self.report(
                tx,
                ProxyRequestEvent::PropagationBroken {
                    id: ctx.id,
                    verdict,
                    callee: callee.to_string(),
                    caller,
                    method: req.method.to_string(),
                    path: path.to_string(),
                    trace_id: ctx.trace_id.clone(),
                    count,
                },
            );
        }
    }

    /// Emits a `Started` observation at most once per request, waiting for
    /// room for it: an idle service must not be stopped with a request in it
    /// that nobody counted.
    async fn emit_started(&self, ctx: &mut ProxyCtx) {
        if ctx.started {
            return;
        }
        if let Some(tx) = &self.events {
            ctx.started = tx
                .send(ProxyRequestEvent::Started {
                    id: ctx.id,
                    trace_id: ctx.trace_id.clone(),
                    span_id: ctx.span_id.clone(),
                    parent_span_id: ctx.parent_span_id.clone(),
                    method: ctx.method.clone(),
                    path: ctx.path.clone(),
                    service: ctx.service.clone(),
                    cron: ctx.cron,
                    test: ctx.test.clone(),
                })
                .await
                .is_ok();
        }
    }

    /// Reports `ev`, an observation for the feed alone, on `tx` unless it is
    /// full. A listener that falls behind loses these rather than holding up
    /// requests for them; the drops are counted and warned about, less often
    /// the more there are.
    fn report(&self, tx: &mpsc::Sender<ProxyRequestEvent>, ev: ProxyRequestEvent) {
        if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(ev) {
            let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped.is_power_of_two() {
                tracing::warn!(
                    dropped,
                    "proxy: request observations are not being taken; dropped {dropped} so far"
                );
            }
        }
    }

    /// The peer a [`Forward`] goes to: the next address resolved, resolving
    /// them first when there are none left to try.
    async fn forward_peer(
        &self,
        session: &mut Session,
        ctx: &mut ProxyCtx,
    ) -> pingora::Result<Box<HttpPeer>> {
        let Some(forward) = ctx.forward.as_mut() else {
            return Err(pingora::Error::explain(
                ErrorType::InternalError,
                "not a forwarded request",
            ));
        };
        if forward.next >= forward.addrs.len() {
            match forward.target.resolve(forward.unreachable).await {
                Ok(addrs) if !addrs.is_empty() => {
                    forward.addrs = addrs;
                    forward.next = 0;
                }
                resolved => {
                    let why = resolved
                        .err()
                        .unwrap_or_else(|| "there is nothing to send it to".to_string());
                    ctx.failure = Some(why.clone());
                    return Err(pingora::Error::explain(ErrorType::HTTPStatus(502), why));
                }
            }
        }
        let mut peer = HttpPeer::new(forward.addrs[forward.next], false, String::new());
        // As for a service: a client that reached the app port over h2c
        // reaches what it is sent to over it.
        if session.is_http2() {
            peer.options.alpn = ALPN::H2;
        }
        Ok(Box::new(peer))
    }

    /// Serves the proxy on `listen_addr` until `shutdown` is set to `true`.
    ///
    /// The listener accepts both HTTP/1.1 and cleartext HTTP/2 (h2c) on the one
    /// port: pingora peeks the HTTP/2 connection preface and falls back to
    /// HTTP/1.1 when it isn't there, so browsers and curl are unaffected. gRPC
    /// needs this — its clients open the connection with prior-knowledge h2c and
    /// an HTTP/1.1 response line is not something their framer can read, so
    /// without h2c every call fails at the transport, unary ones included.
    ///
    /// Pingora stops accepting new connections once shutdown is signalled and
    /// drains in-flight requests before this returns.
    pub async fn serve(
        self,
        listen_addr: SocketAddr,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), ServeError> {
        self.serve_at(vec![listen_addr.to_string()], None, shutdown)
            .await
    }

    /// Like [`serve`](Self::serve), on a socket the caller has bound already.
    ///
    /// For a caller that has to know the address before the proxy is up — to
    /// tell others where it will be — and that picked the port by binding
    /// `:0`. Handing over the socket it bound, rather than its address for
    /// the proxy to bind again, leaves no moment in which something else can
    /// take the port or a queued connection can be lost.
    pub async fn serve_listener(
        self,
        listener: std::net::TcpListener,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), ServeError> {
        self.serve_bound(vec![listener], shutdown, None).await
    }

    /// Like [`serve_listener`](Self::serve_listener), with the calls between
    /// services on a listener of their own, `calls`, as a container's
    /// services make theirs to egress (`encore_gateway` ADR 0003). What
    /// arrives on `listener` comes from outside the app — a browser, a
    /// client, a test — and starts its request's context: it is marked, and
    /// its sampling decided, as an entry gateway's, and it is not judged by
    /// the propagation check. What arrives on `calls` is routed by
    /// [`SERVICE_HEADER`] or its first path segment alone, and judged.
    /// Sends `listeners_closed` once both listeners close, before draining
    /// accepted connections on Windows.
    pub async fn serve_listeners(
        mut self,
        listener: std::net::TcpListener,
        calls: std::net::TcpListener,
        shutdown: watch::Receiver<bool>,
        listeners_closed: Option<oneshot::Sender<()>>,
    ) -> Result<(), ServeError> {
        self.calls = Some(calls.local_addr().map_err(ServeError::Listener)?);
        self.serve_bound(vec![listener, calls], shutdown, listeners_closed)
            .await
    }

    async fn serve_bound(
        self,
        listeners: Vec<std::net::TcpListener>,
        shutdown: watch::Receiver<bool>,
        listeners_closed: Option<oneshot::Sender<()>>,
    ) -> Result<(), ServeError> {
        #[cfg(unix)]
        {
            let (addrs, fds) = hand_over(listeners).map_err(ServeError::Listener)?;
            let result = self.serve_at(addrs, fds, shutdown).await;
            if let Some(closed) = listeners_closed {
                let _ = closed.send(());
            }
            result
        }
        #[cfg(windows)]
        {
            self.serve_accepted(listeners, shutdown, listeners_closed)
                .await
        }
    }

    async fn serve_at(
        self,
        listen_addrs: Vec<String>,
        #[cfg_attr(not(unix), allow(unused_variables))] fds: Option<HandedOver>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), ServeError> {
        let mut proxy = pingora::services::listening::Service::new(
            "Encore runtime proxy".into(),
            self.http_proxy()?,
        );
        for addr in &listen_addrs {
            proxy.add_tcp(addr);
        }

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

    fn http_proxy(self) -> Result<HttpProxy<Self>, ServeError> {
        let conf = Arc::new(
            ServerConf::new_with_opt_override(&Opt {
                upgrade: false,
                daemon: false,
                nocapture: false,
                test: false,
                conf: None,
            })
            .ok_or_else(|| {
                ServeError::Config("could not build default server config".to_string())
            })?,
        );

        let mut proxy = http_proxy(&conf, self);
        #[allow(clippy::field_reassign_with_default)]
        let options = {
            let mut options = HttpServerOptions::default();
            options.h2c = true;
            options
        };
        proxy.server_options = Some(options);
        Ok(proxy)
    }

    // Pingora's inherited-listener API is Unix-only. On Windows accept from
    // the original sockets and give Pingora the established connections.
    #[cfg(any(windows, test))]
    async fn serve_accepted(
        self,
        listeners: Vec<std::net::TcpListener>,
        shutdown: watch::Receiver<bool>,
        listeners_closed: Option<oneshot::Sender<()>>,
    ) -> Result<(), ServeError> {
        use pingora::apps::ServerApp;
        use pingora::protocols::l4::listener::Listener;
        use pingora::services::listening::Service;

        let proxy = Arc::new(self.http_proxy()?);
        let connections = tokio_util::task::TaskTracker::new();
        let listeners = listeners
            .into_iter()
            .map(|socket| {
                socket.set_nonblocking(true)?;
                tokio::net::TcpListener::from_std(socket).map(Listener::from)
            })
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(ServeError::Listener)?;
        let mut tasks = tokio::task::JoinSet::new();
        for listener in listeners {
            let proxy = proxy.clone();
            let mut shutdown = shutdown.clone();
            let connections = connections.clone();
            tasks.spawn(async move {
                while !*shutdown.borrow() {
                    let stream = tokio::select! {
                        biased;
                        changed = shutdown.changed() => {
                            if changed.is_err() { break; }
                            continue;
                        }
                        accepted = listener.accept() => accepted,
                    };
                    match stream {
                        Ok(mut stream) => {
                            if let Err(err) = stream.set_nodelay() {
                                tracing::warn!(%err, "setting TCP_NODELAY on proxy connection");
                            }
                            connections.spawn(Service::handle_event(
                                Box::new(stream),
                                proxy.clone(),
                                shutdown.clone(),
                            ));
                        }
                        Err(err) => {
                            tracing::warn!(%err, "accepting proxy connection");
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    }
                }
            });
        }
        while let Some(task) = tasks.join_next().await {
            if let Err(err) = task {
                tasks.shutdown().await;
                return Err(ServeError::Listener(std::io::Error::other(err)));
            }
        }
        if let Some(closed) = listeners_closed {
            let _ = closed.send(());
        }
        // Wake idle HTTP readers before waiting for connection tasks to exit.
        proxy.cleanup().await;
        connections.close();
        connections.wait().await;
        Ok(())
    }
}

/// The table pingora takes an already-bound socket from, by the address it is
/// told to listen on: the one it otherwise hands a listener over in during a
/// graceful upgrade.
#[cfg(unix)]
type HandedOver = pingora::server::ListenFds;
#[cfg(not(unix))]
type HandedOver = ();

/// Puts `listeners` where pingora will take them from, returning the
/// addresses to tell pingora to listen on.
#[cfg(unix)]
fn hand_over(
    listeners: Vec<std::net::TcpListener>,
) -> std::io::Result<(Vec<String>, Option<HandedOver>)> {
    use std::os::fd::IntoRawFd;
    let mut fds = pingora::server::Fds::new();
    let mut addrs = Vec::with_capacity(listeners.len());
    for listener in listeners {
        let addr = listener.local_addr()?.to_string();
        // Pingora's runtime takes it as it would a socket of its own: one
        // that does not block.
        listener.set_nonblocking(true)?;
        // Pingora owns it from here, and closes it when it is done.
        fds.add(addr.clone(), listener.into_raw_fd());
        addrs.push(addr);
    }
    Ok((addrs, Some(Arc::new(fds.into()))))
}

#[async_trait]
impl<R: UpstreamResolver> ProxyHttp for Proxy<R> {
    type CTX = ProxyCtx;

    fn new_ctx(&self) -> Self::CTX {
        let id = self.counter.fetch_add(1, Ordering::Relaxed);
        ProxyCtx {
            upstream_host: None,
            upstream_path: None,
            id,
            trace_id: String::new(),
            span_id: String::new(),
            parent_span_id: String::new(),
            held_ms: 0,
            start: Instant::now(),
            received: SystemTime::now(),
            span: None,
            method: String::new(),
            path: String::new(),
            service: String::new(),
            started: false,
            cron: false,
            test: String::new(),
            routed: None,
            forward: None,
            failure: None,
            entry: false,
        }
    }

    async fn request_filter(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<bool>
    where
        Self::CTX: Send + Sync,
    {
        ctx.entry = self.is_entry(session);
        // A call between services names its service by its header or its
        // first path segment, as egress has it: the app port's names are
        // for what comes from outside.
        if self.is_call(ctx) {
            return Ok(false);
        }
        let Some(app) = &self.app else {
            return Ok(false);
        };
        let header = session.req_header();
        // A request naming its service is a call between the app's parts,
        // or a gateway's: routed as it always is.
        if self.target.is_some() || header.headers.contains_key(SERVICE_HEADER) {
            return Ok(false);
        }
        let request = AppRequest {
            host: request_host(header),
            path: header.uri.path().to_string(),
            accept: accept_of(header),
        };
        match app.route(&request).await {
            AppRoute::Service {
                name,
                path,
                keep_host,
            } => {
                ctx.routed = Some((name, path, keep_host));
                Ok(false)
            }
            AppRoute::Forward(forward) => {
                let path = match session.req_header().uri.query() {
                    Some(query) => format!("{}?{query}", forward.path),
                    None => forward.path,
                };
                ctx.forward = Some(Forwarding {
                    _open: forward.target.open(),
                    target: forward.target,
                    name: forward.name,
                    path,
                    prefix: forward.prefix,
                    host: request.host,
                    addrs: Vec::new(),
                    next: 0,
                    unreachable: None,
                    status: 0,
                    reported: false,
                });
                Ok(false)
            }
            AppRoute::Respond(response) => {
                let mut resp = ResponseHeader::build(response.status, Some(3))?;
                resp.insert_header(http::header::CONTENT_TYPE, response.content_type)?;
                resp.insert_header(http::header::CONTENT_LENGTH, response.body.len())?;
                resp.insert_header(http::header::CACHE_CONTROL, "no-store")?;
                let head = session.req_header().method == http::Method::HEAD;
                session.write_response_header(Box::new(resp), head).await?;
                if !head {
                    session
                        .write_response_body(Some(Bytes::from(response.body)), true)
                        .await?;
                }
                Ok(true)
            }
        }
    }

    async fn upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Box<HttpPeer>> {
        if ctx.forward.is_some() {
            return self.forward_peer(session, ctx).await;
        }
        // Take the service from the `x-encore-service` header, or failing that
        // the first path segment, and compute the path the upstream should see
        // (query preserved either way). Scope the borrow of the request header
        // so it ends before the await.
        let client = session
            .client_addr()
            .and_then(|a| a.as_inet())
            .map(|a| a.ip());
        let (service, rest, upstream_path, method, incoming_path) = {
            let header = session.req_header();
            let method = header.method.to_string();
            let path_and_query = header.uri.path_and_query();
            let path = path_and_query.map_or("/", |pq| pq.path());
            let incoming_path = path.to_string();
            let query = path_and_query.and_then(|pq| pq.query());

            let (service, rest) = match (&self.target, &ctx.routed) {
                (Some(target), _) => (target.as_str(), path),
                (None, Some((service, rest, _))) => (service.as_str(), rest.as_str()),
                (None, None) => route(header.headers.get(SERVICE_HEADER), path).map_err(|err| {
                    pingora::Error::explain(ErrorType::HTTPStatus(err.status()), err.message())
                })?,
            };

            let upstream_path = match query {
                Some(query) => format!("{rest}?{query}"),
                None => rest.to_string(),
            };
            (
                service.to_string(),
                rest.to_string(),
                upstream_path,
                method,
                incoming_path,
            )
        };

        // The request's trace, for the feed. `traceparent` itself is
        // forwarded as it came.
        if let Some((trace_id, span_id)) = session
            .req_header()
            .headers
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_traceparent)
        {
            ctx.trace_id = trace_id.to_string();
            ctx.span_id = span_id.to_string();
            // The caller's span, which the request record reports.
            ctx.parent_span_id = span_id.to_string();
        }

        // Record the request on the spine before resolving, so failures to route
        // (a service that won't start → 502) still appear in the feed.
        ctx.method = method;
        ctx.path = incoming_path;
        ctx.service = service.clone();
        // What a client elsewhere sends is stripped of it: see
        // `upstream_request_filter`.
        ctx.cron = !self.is_call(ctx)
            && from_this_machine(session)
            && is_cron_run(&session.req_header().headers);
        ctx.test = session
            .req_header()
            .headers
            .get(encore_reqauth::reqctx::header_name(
                encore_telemetry::propagation::TEST_FIELD,
            ))
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        self.emit_started(ctx).await;

        let resolving = Instant::now();
        let held_from = SystemTime::now();
        let resolved = self.resolver.resolve_for(&service, ctx.id).await;
        ctx.held_ms = resolving.elapsed().as_millis() as u64;

        // A retry calls `upstream_peer` again: the request keeps its span.
        let header = session.req_header();
        if ctx.span.is_none() {
            if let Some(tracer) = &self.tracer {
                ctx.span = if ctx.entry {
                    tracer.start_entry(header, &service, &rest, client, ctx.received)
                } else {
                    tracer.start(header, &service, &rest, client, ctx.received)
                };
            }
            // A request from outside the app is no service's call: it is
            // where a request's context begins, as at an entry gateway.
            if !ctx.entry {
                self.check_call(header, &service, &rest, ctx);
            }
        }
        // A hold for the service to start, under the request's span:
        // whether or not it started.
        let held = match &resolved {
            Ok(upstream) => upstream.started.then_some(None),
            Err(err) => err.started().then_some(Some(err)),
        };
        if let (Some(failure), Some(span)) = (held, &ctx.span) {
            span.held(held_from, SystemTime::now(), failure);
        }

        let upstream = resolved.map_err(|err| {
            // An unknown service is a routing problem (404); anything else means
            // the service exists but its upstream is unavailable (502).
            let code = match err {
                ResolveError::UnknownService(_) => 404,
                _ => 502,
            };
            pingora::Error::because(
                ErrorType::HTTPStatus(code),
                "could not resolve service upstream",
                err,
            )
        })?;

        let sni = upstream.host.clone().unwrap_or_default();
        let mut peer = HttpPeer::new(upstream.addr, upstream.tls, sni);
        // Carry the client's protocol through to the service. A gRPC call lives
        // in HTTP/2 — its streams and its `grpc-status` trailer have no HTTP/1.1
        // equivalent — so downgrading this hop would strip the call apart even
        // though the listener accepted it. Cleartext has no ALPN to negotiate
        // with, so requesting H2 here is prior knowledge: sound only because the
        // client already proved the service speaks HTTP/2 by reaching us over it
        // (a service exposing gRPC serves h2c on the same port). HTTP/1.1
        // clients keep an HTTP/1.1 hop, leaving plain dev servers untouched.
        //
        // Each request gets its own upstream connection (pingora's default of
        // one h2 stream per connection). Multiplexing would pool connections
        // across requests, and a pooled connection outlives the service process
        // it points at — a needless way to fail a call after a hot reload.
        if session.is_http2() {
            peer.options.alpn = ALPN::H2;
        }
        if let Some(span) = ctx.span.as_mut() {
            span.start_upstream(
                &ctx.method,
                &service,
                upstream.tls,
                &upstream.addr.to_string(),
                &upstream_path,
            );
        }
        // A service handed a listener whole is told the host its client asked
        // for, as it would be if it served the listener itself.
        // So is one the app port routed by the name in its host: the host
        // names it.
        let keep_host = ctx.routed.as_ref().is_some_and(|(_, _, keep)| *keep);
        if self.target.is_none() && !keep_host {
            ctx.upstream_host = upstream.host.or_else(|| Some(upstream.addr.to_string()));
        }
        // A new path only where routing took the service's segment off it
        // (path routing): routed by its host, its header, or to the one
        // service, a request goes on with its URI as it came.
        ctx.upstream_path = (rest != ctx.path).then_some(upstream_path);
        Ok(Box::new(peer))
    }

    fn fail_to_connect(
        &self,
        _session: &mut Session,
        peer: &HttpPeer,
        ctx: &mut Self::CTX,
        mut e: Box<pingora::Error>,
    ) -> Box<pingora::Error> {
        if let Some(forward) = ctx.forward.as_mut() {
            // The next address, if there is one; else, once, where it is
            // now: what listened at this port has gone, and is started again.
            forward.next += 1;
            let next = forward.next < forward.addrs.len();
            let again = !next && forward.unreachable.is_none();
            if again {
                forward.unreachable = peer.address().as_inet().map(|addr| addr.port()).or(Some(0));
                forward.addrs.clear();
                forward.next = 0;
            }
            e.set_retry(next || again);
            if !(next || again) {
                ctx.failure = Some(format!(
                    "{}: nothing is listening on {}",
                    forward.name,
                    peer.address()
                ));
            }
            return e;
        }
        if let Some(span) = ctx.span.as_mut() {
            span.end_upstream(Some(&e));
        }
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
        // Pingora's own: retried only on a reused connection, with the
        // request still buffered.
        let mut e = e.more_context(format!("Peer: {peer}"));
        e.retry
            .decide_reuse(client_reused && !session.as_ref().retry_buffer_truncated());
        if let Some(span) = ctx.span.as_mut() {
            span.end_upstream(Some(&e));
        }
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
        if let Some(forward) = ctx.forward.as_mut() {
            forward.status = upstream_response.status.as_u16();
            // A redirect within what the path taken off reaches is sent
            // back under it.
            let location = upstream_response
                .headers
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok());
            if let (Some(prefix), Some(location)) = (&forward.prefix, location) {
                let under = location_under(location, prefix, forward.host.as_deref());
                upstream_response.insert_header(http::header::LOCATION, under)?;
            }
        }
        if let Some(span) = ctx.span.as_mut() {
            span.upstream_response(upstream_response);
        }
        Ok(())
    }

    fn upstream_response_body_filter(
        &self,
        _session: &mut Session,
        _body: &mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Option<std::time::Duration>> {
        if let (true, Some(span)) = (end_of_stream, ctx.span.as_mut()) {
            span.end_upstream(None);
        }
        Ok(None)
    }

    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream_request: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()>
    where
        Self::CTX: Send + Sync,
    {
        // Sent whole: its `Host` and headers as they came. What it reaches —
        // a gateway, a frontend — is what a client reaches anyway.
        if let Some(forward) = &ctx.forward {
            // The path changes only where the router took a prefix off.
            let unchanged = upstream_request.uri.path_and_query().map(|pq| pq.as_str())
                == Some(forward.path.as_str());
            return retarget(
                upstream_request,
                (!unchanged).then_some(forward.path.as_str()),
                false,
            );
        }
        // Services reach the proxy on loopback, and a call's metadata — its
        // caller, its Request Context — is theirs to send. A request from
        // anywhere else, as `encore run --listen 0.0.0.0` lets in, is a
        // client's, and may not claim either: a forged `x-encore-meta-ctx-user`
        // would reach the service as if a gateway's Middleware had set it.
        // Nor may it say it is a cron job's run, which the daemon sends.
        if !from_this_machine(session) {
            strip_meta(upstream_request);
        }
        // A service's call is its own, never a cron job's run, which the
        // daemon sends to the app port.
        if self.is_call(ctx) {
            strip_cron(upstream_request);
        }
        if let Some(host) = &ctx.upstream_host {
            upstream_request.insert_header("Host", host.as_str())?;
        }
        // The routing directive addressed the proxy, not the service; forwarding
        // it would leak the proxy's plumbing into the application.
        upstream_request.remove_header(SERVICE_HEADER);
        if let Some(span) = &ctx.span {
            span.inject(upstream_request)?;
        }
        // The service is handed a request, whoever sent it: the context its
        // calls should carry is the one it is sent here.
        if self.propagation.is_some() {
            let marked = propagation::with_mark(
                tracestate_of(&upstream_request.headers).as_deref(),
                carries_context(&upstream_request.headers),
            );
            upstream_request.insert_header("tracestate", marked)?;
        }
        retarget(
            upstream_request,
            ctx.upstream_path.as_deref(),
            ctx.upstream_host.is_some(),
        )?;
        Ok(())
    }

    async fn request_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        _end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()>
    where
        Self::CTX: Send + Sync,
    {
        if let (Some(span), Some(chunk)) = (&mut ctx.span, body) {
            span.request_body(chunk);
        }
        Ok(())
    }

    fn response_body_filter(
        &self,
        _session: &mut Session,
        body: &mut Option<Bytes>,
        _end_of_stream: bool,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Option<std::time::Duration>>
    where
        Self::CTX: Send + Sync,
    {
        if let (Some(forward), Some(chunk)) = (&mut ctx.forward, body.as_ref())
            && forward.status >= 400
            && !forward.reported
        {
            forward.reported = true;
            forward.target.refused(forward.status, chunk);
        }
        if let (Some(span), Some(chunk)) = (&mut ctx.span, body) {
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
        if let Some(span) = ctx.span.as_mut() {
            span.response_trailers(trailers);
        }
        Ok(None)
    }

    async fn logging(&self, session: &mut Session, e: Option<&pingora::Error>, ctx: &mut Self::CTX)
    where
        Self::CTX: Send + Sync,
    {
        let resp = session.response_written();
        let status = resp.map_or(0, |resp| resp.status.as_u16());
        if let Some(mut span) = ctx.span.take() {
            span.record_exchange(resp);
            span.end(status, e);
        }
        if !ctx.started {
            return;
        }
        if let Some(tx) = &self.events {
            // Waits for room, as the start did: the request is counted out.
            let _ = tx
                .send(ProxyRequestEvent::Ended {
                    id: ctx.id,
                    status,
                    duration_ms: ctx.start.elapsed().as_millis() as u64,
                    held_ms: ctx.held_ms,
                    error: status == 0 || status >= 400,
                })
                .await;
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

        // What the app port could not send a request to says why, for the
        // browser that asked.
        let body = ctx.failure.take().map(|why| format!("{why}\n"));
        let resp = match (&body, code) {
            (Some(body), _) => {
                let mut resp = error_resp::gen_error_response(code);
                let _ = resp.insert_header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8");
                let _ = resp.insert_header(http::header::CONTENT_LENGTH, body.len());
                resp
            }
            (None, 502) => error_resp::HTTP_502_RESPONSE.clone(),
            (None, 400) => error_resp::HTTP_400_RESPONSE.clone(),
            (None, _) => error_resp::gen_error_response(code),
        };

        session.set_keepalive(None);
        let written = session
            .write_response_header(Box::new(resp), body.is_none())
            .await;
        let written = match (written, body) {
            (Ok(()), Some(body)) => {
                session
                    .write_response_body(Some(Bytes::from(body)), true)
                    .await
            }
            (written, _) => written,
        };
        written.unwrap_or_else(|e| {
            let mut log = || tracing::error!("failed to send error response to downstream: {e}");
            match &ctx.span {
                Some(span) => span.in_scope(&mut log),
                None => log(),
            }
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
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    /// Reserves a free localhost port by binding and immediately releasing it.
    /// Polls `addr` until a TCP connection succeeds or `timeout` elapses.
    /// Returns whether it became connectable.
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

    #[test]
    fn parse_traceparent_takes_only_valid_values() {
        let trace = "0af7651916cd43dd8448eb211c80319c";
        let span = "b7ad6b7169203331";
        assert_eq!(
            parse_traceparent(&format!("00-{trace}-{span}-01")),
            Some((trace, span))
        );
        for invalid in [
            "garbage",
            "00-00000000000000000000000000000000-b7ad6b7169203331-01",
            "00-0af7651916cd43dd8448eb211c80319c-0000000000000000-01",
            "01-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01-x",
        ] {
            assert_eq!(parse_traceparent(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn split_service_extracts_first_segment() {
        assert_eq!(split_service("/foo/bar"), Some(("foo", "/bar")));
        assert_eq!(split_service("/foo/bar/baz"), Some(("foo", "/bar/baz")));
        assert_eq!(split_service("/foo"), Some(("foo", "/")));
        assert_eq!(split_service("/foo/"), Some(("foo", "/")));
        // Missing or empty leading segment.
        assert_eq!(split_service("/"), None);
        assert_eq!(split_service(""), None);
        assert_eq!(split_service("//bar"), None);
    }

    fn header(value: &str) -> http::HeaderValue {
        http::HeaderValue::from_str(value).unwrap()
    }

    #[test]
    fn route_falls_back_to_the_path_when_no_header_is_present() {
        assert_eq!(route(None, "/foo/bar"), Ok(("foo", "/bar")));
        assert_eq!(route(None, "/foo"), Ok(("foo", "/")));
        assert_eq!(route(None, "/"), Err(RouteError::NoService));
    }

    #[test]
    fn route_prefers_the_header_and_leaves_the_path_alone() {
        let svc = header("billing");
        // The whole path reaches the upstream — nothing is stripped.
        assert_eq!(route(Some(&svc), "/foo/bar"), Ok(("billing", "/foo/bar")));
        assert_eq!(route(Some(&svc), "/"), Ok(("billing", "/")));
        // Even a path whose first segment names a different service.
        assert_eq!(route(Some(&svc), "/users/1"), Ok(("billing", "/users/1")));
        // Surrounding whitespace in the header is ignored.
        assert_eq!(
            route(Some(&header(" billing ")), "/x"),
            Ok(("billing", "/x"))
        );
    }

    #[test]
    fn route_rejects_an_unusable_header_rather_than_falling_back() {
        // Empty or blank: the client asked for header routing and got it wrong.
        // Falling back to "/users" here would silently hit the wrong service.
        assert_eq!(
            route(Some(&header("")), "/users/1"),
            Err(RouteError::BadHeader)
        );
        assert_eq!(
            route(Some(&header("   ")), "/users/1"),
            Err(RouteError::BadHeader)
        );
        // Not valid ASCII.
        let raw = http::HeaderValue::from_bytes(b"\xff\xfe").unwrap();
        assert_eq!(route(Some(&raw), "/users/1"), Err(RouteError::BadHeader));
    }

    #[test]
    fn route_errors_carry_the_right_status() {
        assert_eq!(RouteError::BadHeader.status(), 400);
        assert_eq!(RouteError::NoService.status(), 404);
    }

    /// A resolver that always returns a fixed upstream.
    struct FixedResolver {
        addr: SocketAddr,
    }

    #[async_trait]
    impl UpstreamResolver for FixedResolver {
        async fn resolve(&self, _service: &str) -> Result<Upstream, ResolveError> {
            Ok(Upstream {
                addr: self.addr,
                host: Some("127.0.0.1".to_string()),
                tls: false,
                started: false,
            })
        }
    }

    /// Spawns a minimal HTTP server that echoes back the request target it
    /// received as the response body, so tests can assert the forwarded path.
    ///
    /// It also reports whether the request still carried [`SERVICE_HEADER`], as
    /// the `x-saw-service-header` response header, so tests can assert the proxy
    /// consumed it, and the `traceparent` and `tracestate` it received as
    /// `x-saw-traceparent` and `x-saw-tracestate`, its `Host` as
    /// `x-saw-host`, and its cron trigger, in either spelling, as
    /// `x-saw-cron-trigger`. Kept out of the body so path assertions stay
    /// exact.
    async fn spawn_echo() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&buf[..n]);
                    // The request target is the second token of the request line.
                    let target = head.split_whitespace().nth(1).unwrap_or("").to_string();
                    let saw = if head.to_lowercase().contains(SERVICE_HEADER) {
                        "yes"
                    } else {
                        "no"
                    };
                    let header = |wanted: &str| {
                        head.lines()
                            .find_map(|l| {
                                let (name, value) = l.split_once(':')?;
                                name.eq_ignore_ascii_case(wanted).then(|| value.trim())
                            })
                            .unwrap_or("")
                            .to_string()
                    };
                    let traceparent = header("traceparent");
                    let tracestate = header("tracestate");
                    let host = header("host");
                    let cron =
                        header(platform::CRON_TRIGGER_HEADER) + &header("x_encore_cron_trigger");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nx-saw-service-header: {saw}\r\nx-saw-traceparent: {traceparent}\r\nx-saw-tracestate: {tracestate}\r\nx-saw-host: {host}\r\nx-saw-cron-trigger: {cron}\r\nconnection: close\r\n\r\n{target}",
                        target.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }

    async fn get(proxy_addr: SocketAddr, target: &str) -> String {
        get_with(proxy_addr, target, &[]).await
    }

    /// Like [`get`], but sends the given extra request headers.
    async fn get_with(proxy_addr: SocketAddr, target: &str, headers: &[(&str, &str)]) -> String {
        let mut conn = TcpStream::connect(proxy_addr).await.unwrap();
        let mut req = format!("GET {target} HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n");
        for (name, value) in headers {
            req.push_str(&format!("{name}: {value}\r\n"));
        }
        req.push_str("\r\n");
        conn.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    /// Starts a proxy in front of `upstream_addr`, returning its address and
    /// the shutdown sender.
    async fn start_proxy(upstream_addr: SocketAddr) -> (SocketAddr, watch::Sender<bool>) {
        let proxy = Proxy::new(Arc::new(FixedResolver {
            addr: upstream_addr,
        }));
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(proxy_addr_listener, shutdown_rx));
        assert!(
            wait_until_listening(proxy_addr, Duration::from_secs(5)).await,
            "proxy did not start listening"
        );
        (proxy_addr, shutdown_tx)
    }

    /// A proxy handed a socket serves on that socket: its port is the one the
    /// caller bound, and it was never free for anything else to take.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serves_on_the_socket_it_is_handed() {
        let upstream_addr = spawn_echo().await;
        let proxy = Proxy::new(Arc::new(FixedResolver {
            addr: upstream_addr,
        }));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        // A client can send while the daemon still owns the listener. Closing
        // it and rebinding the same address would discard this request.
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client
            .write_all(b"GET /svc/hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        // Also exercise the Windows accept loop on Unix CI.
        #[cfg(unix)]
        let served = tokio::spawn(proxy.serve_accepted(vec![listener], shutdown_rx, None));
        #[cfg(windows)]
        let served = tokio::spawn(proxy.serve_listener(listener, shutdown_rx));
        let mut resp = String::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_to_string(&mut resp))
            .await
            .unwrap()
            .unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "got:\n{resp}");
        assert!(resp.ends_with("/hello"), "got:\n{resp}");
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), served)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn shutdown_closes_idle_keepalive_connection() {
        let proxy = Proxy::new(Arc::new(FixedResolver {
            addr: spawn_echo().await,
        }));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        let served = tokio::spawn(proxy.serve_accepted(vec![listener], stopped, None));
        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(
                b"GET /svc/hello HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n",
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(client.read_u8().await.unwrap());
            }
            assert!(headers.starts_with(b"HTTP/1.1 200"));
            let mut body = [0; 6];
            client.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, b"/hello");
        })
        .await
        .expect("proxy did not answer the request");
        // Observe an open, idle connection before triggering shutdown.
        assert!(
            tokio::time::timeout(Duration::from_millis(100), client.read_u8())
                .await
                .is_err()
        );
        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), served)
            .await
            .expect("idle keep-alive connection blocked proxy shutdown")
            .unwrap()
            .unwrap();
        assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn shutdown_waits_for_an_accepted_request() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy = Proxy::new(Arc::new(FixedResolver {
                addr: upstream.local_addr().unwrap(),
            }));
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (shutdown, stopped) = watch::channel(false);
            let calls = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let calls_addr = calls.local_addr().unwrap();
            let (closed, listeners_closed) = oneshot::channel();
            let mut served =
                tokio::spawn(proxy.serve_accepted(vec![listener, calls], stopped, Some(closed)));
            let client = tokio::spawn(async move { get(addr, "/svc/hello").await });
            let (mut connection, _) = upstream.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(connection.read_u8().await.unwrap());
            }

            shutdown.send(true).unwrap();
            tokio::time::timeout(Duration::from_secs(1), listeners_closed)
                .await
                .expect("listeners did not close before the in-flight response")
                .unwrap();
            assert!(TcpStream::connect(addr).await.is_err());
            assert!(TcpStream::connect(calls_addr).await.is_err());
            // The upstream still owes the client a response.
            assert!(
                tokio::time::timeout(Duration::from_millis(100), &mut served)
                    .await
                    .is_err(),
                "proxy shut down while the upstream request was in flight"
            );
            connection
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone")
                .await
                .unwrap();
            assert!(client.await.unwrap().ends_with("done"));
            served.await.unwrap().unwrap();
        })
        .await
        .expect("proxy failed to drain");
    }

    /// A listener that falls behind holds requests up rather than missing
    /// one: a request whose start finds no room waits for it, and every
    /// request is reported, its end after its start.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waits_for_a_full_listener() {
        let upstream_addr = spawn_echo().await;
        let (events_tx, mut events) = mpsc::channel(1);
        let proxy = Proxy::new_with_events(
            Arc::new(FixedResolver {
                addr: upstream_addr,
            }),
            events_tx,
        );
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(proxy_addr_listener, shutdown_rx));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        // The first request's start fills the listener, and the second waits.
        let first = tokio::spawn(async move { get(proxy_addr, "/svc/a").await });
        let Some(ProxyRequestEvent::Started { id: a, .. }) = events.recv().await else {
            panic!("the first request's start is reported");
        };
        // Its end takes the room again.
        let second = tokio::spawn(async move { get(proxy_addr, "/svc/b").await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !second.is_finished(),
            "a request waits for room for its events"
        );

        // Each request is reported, its end after its start.
        let mut started = vec![a];
        let mut ended = Vec::new();
        while ended.len() < 2 {
            match events
                .recv()
                .await
                .expect("the proxy reports every request")
            {
                ProxyRequestEvent::Started { id, .. } => started.push(id),
                ProxyRequestEvent::Ended { id, .. } => {
                    assert!(started.contains(&id), "{id} ended before it started");
                    ended.push(id);
                }
                ProxyRequestEvent::PropagationBroken { .. } => {}
            }
        }
        assert_eq!(started.len(), 2);
        let (first, second) = (first.await.unwrap(), second.await.unwrap());
        assert!(first.ends_with("/a"), "got:\n{first}");
        assert!(second.ends_with("/b"), "got:\n{second}");
    }

    /// A request that arrives inside a trace is reported as part of it, with
    /// the span that made it; one that doesn't is in none.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn continues_an_incoming_trace_and_reports_the_caller() {
        let upstream_addr = spawn_echo().await;
        let (events_tx, mut events) = mpsc::channel(64);
        let proxy = Proxy::new_with_events(
            Arc::new(FixedResolver {
                addr: upstream_addr,
            }),
            events_tx,
        );
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(proxy_addr_listener, shutdown_rx));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        let trace = "4f2a91c0e7d3b1184f2a91c0e7d3b118";
        let caller = "00f067aa0ba902b7";
        let traceparent = format!("00-{trace}-{caller}-01");
        get_with(proxy_addr, "/svc/a", &[("traceparent", &traceparent)]).await;
        get(proxy_addr, "/svc/b").await;

        let mut started = Vec::new();
        while started.len() < 2 {
            match events.recv().await.expect("the proxy reports its requests") {
                ProxyRequestEvent::Started {
                    trace_id,
                    span_id,
                    parent_span_id,
                    ..
                } => started.push((trace_id, span_id, parent_span_id)),
                ProxyRequestEvent::Ended { .. } | ProxyRequestEvent::PropagationBroken { .. } => {}
            }
        }
        let (inside, outside) = (&started[0], &started[1]);
        assert_eq!((inside.0.as_str(), inside.2.as_str()), (trace, caller));
        // The proxy is not a hop of its own: the caller's `traceparent` goes
        // on as it came.
        assert_eq!(inside.1, caller);
        // No traceparent: no trace, and no caller.
        assert_eq!(outside, &(String::new(), String::new(), String::new()));
    }

    /// A request with the headers the platform sends a cron job's run with
    /// is reported as a run; one without them is not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reports_a_cron_jobs_run_as_one() {
        let upstream_addr = spawn_echo().await;
        let (events_tx, mut events) = mpsc::channel(64);
        let proxy = Proxy::new_with_events(
            Arc::new(FixedResolver {
                addr: upstream_addr,
            }),
            events_tx,
        );
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(proxy_addr_listener, shutdown_rx));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        get_with(
            proxy_addr,
            "/svc/cleanup",
            &[
                (platform::CRON_TRIGGER_HEADER, "manual"),
                (platform::CRON_EXECUTION_HEADER, "1"),
            ],
        )
        .await;
        get(proxy_addr, "/svc/users").await;

        let mut started = Vec::new();
        while started.len() < 2 {
            match events.recv().await.expect("the proxy reports its requests") {
                ProxyRequestEvent::Started { path, cron, .. } => started.push((path, cron)),
                ProxyRequestEvent::Ended { .. } | ProxyRequestEvent::PropagationBroken { .. } => {}
            }
        }
        assert_eq!(
            started,
            [
                ("/svc/cleanup".to_string(), true),
                ("/svc/users".to_string(), false)
            ]
        );
    }

    /// A cron job's run comes to the app port, from outside the app: a call
    /// between services is never one, and its cron headers are removed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_between_services_is_never_a_cron_jobs_run() {
        let upstream = spawn_echo().await;
        let (events_tx, mut events) = mpsc::channel(64);
        let proxy = Proxy::new_with_events(Arc::new(FixedResolver { addr: upstream }), events_tx);
        let app_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let app = app_listener.local_addr().unwrap();
        let calls_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let calls = calls_listener.local_addr().unwrap();
        let (_shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listeners(app_listener, calls_listener, stopped, None));
        assert!(wait_until_listening(app, Duration::from_secs(5)).await);
        assert!(wait_until_listening(calls, Duration::from_secs(5)).await);

        let cron = [
            (platform::CRON_TRIGGER_HEADER, "scheduled"),
            (platform::CRON_EXECUTION_HEADER, "1"),
        ];
        let resp = get_with(app, "/svc/cleanup", &cron).await;
        assert!(resp.contains("x-saw-cron-trigger: scheduled"), "{resp}");
        let resp = get_with(calls, "/svc/refund", &cron).await;
        assert!(resp.contains("200 OK"), "{resp}");
        assert!(resp.contains("x-saw-cron-trigger: \r\n"), "{resp}");
        // Nor in the spelling a WSGI app reads as the same header.
        let resp = get_with(calls, "/svc/refund", &[("x_encore_cron_trigger", "manual")]).await;
        assert!(resp.contains("x-saw-cron-trigger: \r\n"), "{resp}");

        let mut started = Vec::new();
        while started.len() < 3 {
            match events.recv().await.expect("the proxy reports its requests") {
                ProxyRequestEvent::Started { path, cron, .. } => started.push((path, cron)),
                ProxyRequestEvent::Ended { .. } | ProxyRequestEvent::PropagationBroken { .. } => {}
            }
        }
        assert_eq!(
            started,
            [
                ("/svc/cleanup".to_string(), true),
                ("/svc/refund".to_string(), false),
                ("/svc/refund".to_string(), false)
            ]
        );
    }

    /// Streaming responses must flow through unbuffered: the client sees the
    /// first SSE event while the upstream still holds the connection open.
    /// (A proxy that buffers until EOF would deliver nothing here.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn streams_response_bodies_unbuffered() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();
        // The upstream sends one event and then keeps the connection open
        // until told to finish (after the client has asserted receipt).
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: one\n\n",
                )
                .await
                .unwrap();
            let _ = release_rx.await;
            let _ = stream.shutdown().await;
        });

        let (proxy_addr, shutdown_tx) = start_proxy(upstream_addr).await;

        let mut conn = TcpStream::connect(proxy_addr).await.unwrap();
        conn.write_all(
            b"GET /svc/watch HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n",
        )
        .await
        .unwrap();
        // Read until the first event arrives — while the upstream connection
        // is still open.
        let received = tokio::time::timeout(Duration::from_secs(5), async {
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            loop {
                let n = conn.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return got;
                }
                got.extend_from_slice(&buf[..n]);
                if String::from_utf8_lossy(&got).contains("data: one\n\n") {
                    return got;
                }
            }
        })
        .await
        .expect("first event must arrive before the upstream closes");
        let text = String::from_utf8_lossy(&received);
        assert!(text.contains("200"), "{text}");
        assert!(text.contains("data: one\n\n"), "{text}");

        let _ = release_tx.send(());
        let _ = shutdown_tx.send(true);
    }

    /// A gRPC call is HTTP/2 from end to end: the client opens the connection
    /// with the h2c preface (no ALPN to negotiate with on cleartext), and the
    /// call's outcome arrives as a `grpc-status` trailer after the body. An
    /// HTTP/1.1 hop anywhere in between fails it outright — a plain HTTP/1.1
    /// listener doesn't even get as far as the request, since the client reads
    /// the status line as a malformed HTTP/2 frame.
    ///
    /// The upstream here is HTTP/2-only, so reaching it at all proves the
    /// second hop stayed on HTTP/2 too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proxies_grpc_over_h2c_end_to_end() {
        use bytes::Bytes;
        use std::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();
        // What the upstream saw: the request target, and the body the client
        // streamed to it.
        type RecordedRequest = (String, Vec<u8>);
        let seen: Arc<Mutex<Option<RecordedRequest>>> = Arc::new(Mutex::new(None));

        let upstream_seen = seen.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            // Speaks HTTP/2 only: an HTTP/1.1 request would fail this handshake.
            let mut conn = h2::server::handshake(stream).await.unwrap();
            // Each stream on a task of its own: `accept` is what drives the
            // connection, so frames arriving while a stream is being served
            // (its body, its END_STREAM) are read only while it is polled.
            while let Some(accepted) = conn.accept().await {
                let upstream_seen = upstream_seen.clone();
                tokio::spawn(async move {
                    let (request, mut respond) = accepted.unwrap();
                    let path = request.uri().path().to_string();
                    let mut body = request.into_body();
                    let mut received = Vec::new();
                    while let Some(chunk) = body.data().await {
                        let chunk = chunk.unwrap();
                        body.flow_control().release_capacity(chunk.len()).unwrap();
                        received.extend_from_slice(&chunk);
                    }
                    *upstream_seen.lock().unwrap() = Some((path, received));

                    let response = http::Response::builder()
                        .status(200)
                        .header("content-type", "application/grpc")
                        .body(())
                        .unwrap();
                    let mut send = respond.send_response(response, false).unwrap();
                    // A length-prefixed protobuf frame, then the status trailer.
                    send.send_data(Bytes::from_static(b"\x00\x00\x00\x00\x02hi"), false)
                        .unwrap();
                    let mut trailers = http::HeaderMap::new();
                    trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                    trailers.insert("grpc-message", http::HeaderValue::from_static("ok"));
                    send.send_trailers(trailers).unwrap();
                });
            }
        });

        let (proxy_addr, shutdown_tx) = start_proxy(upstream_addr).await;

        let run = tokio::time::timeout(Duration::from_secs(10), async {
            let tcp = TcpStream::connect(proxy_addr).await.unwrap();
            // Prior-knowledge h2c: the client writes the preface immediately.
            let (client, connection) = h2::client::handshake(tcp).await.unwrap();
            tokio::spawn(async move {
                let _ = connection.await;
            });
            let mut client = client.ready().await.unwrap();

            let request = http::Request::builder()
                .method(http::Method::POST)
                .uri(format!("http://{proxy_addr}/svc/greet.Greeter/SayHello"))
                .header("content-type", "application/grpc")
                .header("te", "trailers")
                .body(())
                .unwrap();
            let (response, mut request_body) = client.send_request(request, false).unwrap();
            request_body
                .send_data(Bytes::from_static(b"\x00\x00\x00\x00\x02yo"), true)
                .unwrap();

            let response = response.await.unwrap();
            assert_eq!(response.status(), 200);
            assert_eq!(
                response.headers().get("content-type").unwrap(),
                "application/grpc"
            );

            let mut body = response.into_body();
            let mut received = Vec::new();
            while let Some(chunk) = body.data().await {
                let chunk = chunk.unwrap();
                body.flow_control().release_capacity(chunk.len()).unwrap();
                received.extend_from_slice(&chunk);
            }
            assert_eq!(received, b"\x00\x00\x00\x00\x02hi");

            // The trailer is where a gRPC call's status lives; losing it is
            // indistinguishable to the client from a call that never finished.
            let trailers = body.trailers().await.unwrap().expect("grpc trailers");
            assert_eq!(trailers.get("grpc-status").unwrap(), "0");
            assert_eq!(trailers.get("grpc-message").unwrap(), "ok");
        })
        .await;
        run.expect("gRPC round-trip timed out");

        let (path, body) = seen
            .lock()
            .unwrap()
            .clone()
            .expect("upstream saw a request");
        // Routed by the leading segment like any other request, so the upstream
        // sees the gRPC path it expects.
        assert_eq!(path, "/greet.Greeter/SayHello");
        assert_eq!(body, b"\x00\x00\x00\x00\x02yo");

        let _ = shutdown_tx.send(true);
    }

    /// A proxy that holds back the end of each request's body, so that the
    /// upstream's answer is read before it.
    struct EndsLate(SocketAddr);

    #[async_trait]
    impl ProxyHttp for EndsLate {
        type CTX = ();

        fn new_ctx(&self) -> Self::CTX {}

        async fn upstream_peer(
            &self,
            _session: &mut Session,
            _ctx: &mut Self::CTX,
        ) -> pingora::Result<Box<HttpPeer>> {
            Ok(Box::new(HttpPeer::new(self.0, false, String::new())))
        }

        async fn request_body_filter(
            &self,
            session: &mut Session,
            _body: &mut Option<Bytes>,
            _end_of_stream: bool,
            _ctx: &mut Self::CTX,
        ) -> pingora::Result<()> {
            if !session.was_upgraded() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Ok(())
        }
    }

    /// Pingora must not take the end of an upgrade request's empty body for
    /// the end of the upgraded connection, which it did when it read the
    /// upstream's 101 first: https://github.com/cloudflare/pingora/issues/946.
    /// The order is forced here, as it seldom comes about by itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_upgrade_outlives_the_end_of_its_request() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = listener.local_addr().unwrap();
        // It ends once the proxy closes its side of the connection.
        let served = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await.unwrap();
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: upgrade\r\n\r\n")
                .await
                .unwrap();
            while let Ok(n @ 1..) = stream.read(&mut buf).await {
                if stream.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });

        let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = front.local_addr().unwrap();
        let (_shutdown, stopped) = watch::channel(false);
        tokio::spawn(async move {
            let (stream, _) = front.accept().await.unwrap();
            let stream = pingora::protocols::l4::stream::Stream::from(stream);
            let proxy = pingora::proxy::http_proxy(
                &Arc::new(pingora::server::configuration::ServerConf::default()),
                EndsLate(upstream),
            );
            pingora::apps::ServerApp::process_new(&Arc::new(proxy), Box::new(stream), &stopped)
                .await;
        });

        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(
            b"GET /ws HTTP/1.1\r\nHost: localhost\r\nconnection: Upgrade\r\nupgrade: websocket\r\nsec-websocket-key: dGVzdA==\r\nsec-websocket-version: 13\r\n\r\n",
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            while !got.ends_with(b"\r\n\r\n") {
                let n = conn.read(&mut buf).await.unwrap();
                assert!(n > 0, "closed before the 101");
                got.extend_from_slice(&buf[..n]);
            }
            // Past the end of the request's body.
            tokio::time::sleep(Duration::from_millis(100)).await;
            conn.write_all(b"hello").await.unwrap();
            let mut echoed = Vec::new();
            while echoed.len() < 5 {
                let n = conn.read(&mut buf).await.expect("reset before the echo");
                assert!(n > 0, "closed before the echo");
                echoed.extend_from_slice(&buf[..n]);
            }
            assert_eq!(echoed, b"hello");
            // The client's closing it still ends it, for the upstream too.
            drop(conn);
            served.await.unwrap();
        })
        .await
        .expect("timed out");
    }

    /// Upgrade requests (WebSockets) must pass through as a duplex byte
    /// stream: the 101 reaches the client, and bytes flow both ways after
    /// the switch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn passes_upgrades_through_duplex() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = listener.local_addr().unwrap();
        // A protocol-shaped upstream: accept the upgrade, then echo raw bytes.
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]);
            assert!(head.to_lowercase().contains("upgrade: websocket"), "{head}");
            stream
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: upgrade\r\nsec-websocket-accept: dGVzdA==\r\n\r\n",
                )
                .await
                .unwrap();
            // Echo whatever arrives after the switch.
            loop {
                let n = match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                if stream.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });

        let (proxy_addr, shutdown_tx) = start_proxy(upstream_addr).await;

        let mut conn = TcpStream::connect(proxy_addr).await.unwrap();
        conn.write_all(
            b"GET /svc/graphql HTTP/1.1\r\nHost: localhost\r\nconnection: Upgrade\r\nupgrade: websocket\r\nsec-websocket-key: dGVzdA==\r\nsec-websocket-version: 13\r\n\r\n",
        )
        .await
        .unwrap();

        let run = tokio::time::timeout(Duration::from_secs(5), async {
            // Read the 101 response head.
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !String::from_utf8_lossy(&head).contains("\r\n\r\n") {
                let n = conn.read(&mut buf).await.unwrap();
                assert!(n > 0, "connection closed before the 101");
                head.extend_from_slice(&buf[..n]);
            }
            let head_text = String::from_utf8_lossy(&head).to_string();
            assert!(head_text.contains("101"), "{head_text}");

            // Duplex after the switch: send bytes, expect the echo.
            conn.write_all(b"hello-ws").await.unwrap();
            let mut echoed = Vec::new();
            while echoed.len() < "hello-ws".len() {
                let n = conn.read(&mut buf).await.unwrap();
                assert!(n > 0, "connection closed before the echo");
                echoed.extend_from_slice(&buf[..n]);
            }
            assert_eq!(&echoed, b"hello-ws");
        })
        .await;
        run.expect("upgrade round-trip timed out");

        let _ = shutdown_tx.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn routes_by_first_segment_strips_it_and_passes_traceparent_through() {
        let upstream_addr = spawn_echo().await;
        let proxy = Proxy::new(Arc::new(FixedResolver {
            addr: upstream_addr,
        }));

        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();

        let proxy_addr = proxy_addr_listener.local_addr().unwrap();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = tokio::spawn(proxy.serve_listener(proxy_addr_listener, shutdown_rx));

        assert!(
            wait_until_listening(proxy_addr, Duration::from_secs(5)).await,
            "proxy did not start listening"
        );

        // The first segment selects the service; the upstream sees the rest.
        let resp = get(proxy_addr, "/svc/ping").await;
        assert!(resp.contains("200 OK"), "expected 200, got:\n{resp}");
        assert!(
            resp.ends_with("/ping"),
            "upstream should see /ping, got:\n{resp}"
        );

        // The query string is preserved across the rewrite.
        let resp = get(proxy_addr, "/svc/items?page=2").await;
        assert!(
            resp.ends_with("/items?page=2"),
            "expected query preserved, got:\n{resp}"
        );

        // A path with no service segment is a 404 from the proxy itself.
        let resp = get(proxy_addr, "/").await;
        assert!(resp.contains("404"), "expected 404, got:\n{resp}");

        // `traceparent` passes through unchanged, whatever it says, and none
        // is made up.
        let caller = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        for traceparent in [
            caller,
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00",
        ] {
            for headers in [vec![], vec![(SERVICE_HEADER, "svc")]] {
                let mut headers = headers;
                headers.push(("traceparent", traceparent));
                let path = if headers.len() == 2 {
                    "/ping"
                } else {
                    "/svc/ping"
                };
                let resp = get_with(proxy_addr, path, &headers).await;
                assert_eq!(saw_traceparent(&resp), traceparent, "got:\n{resp}");
            }
        }
        let resp = get(proxy_addr, "/svc/ping").await;
        assert_eq!(saw_traceparent(&resp), "", "got:\n{resp}");
        let resp = get_with(proxy_addr, "/svc/ping", &[("traceparent", "garbage")]).await;
        assert_eq!(saw_traceparent(&resp), "garbage", "got:\n{resp}");

        let _ = shutdown_tx.send(true);
        let _ = server.await;
    }

    /// A resolver that records the service names it was asked to resolve.
    struct RecordingResolver {
        addr: SocketAddr,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl UpstreamResolver for RecordingResolver {
        async fn resolve(&self, service: &str) -> Result<Upstream, ResolveError> {
            self.seen.lock().unwrap().push(service.to_string());
            Ok(Upstream {
                addr: self.addr,
                host: Some("127.0.0.1".to_string()),
                tls: false,
                started: false,
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn routes_by_service_header_without_stripping_the_path() {
        let upstream_addr = spawn_echo().await;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let proxy = Proxy::new(Arc::new(RecordingResolver {
            addr: upstream_addr,
            seen: seen.clone(),
        }));
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = tokio::spawn(proxy.serve_listener(proxy_addr_listener, shutdown_rx));
        assert!(
            wait_until_listening(proxy_addr, Duration::from_secs(5)).await,
            "proxy did not start listening"
        );

        // The header names the service and the path arrives intact — including
        // its first segment, which path routing would have eaten.
        let resp = get_with(proxy_addr, "/ping", &[(SERVICE_HEADER, "billing")]).await;
        assert!(resp.contains("200 OK"), "expected 200, got:\n{resp}");
        assert!(resp.ends_with("/ping"), "path must survive, got:\n{resp}");
        // The proxy consumed the routing directive rather than forwarding it.
        assert!(
            resp.contains("x-saw-service-header: no"),
            "header must not reach the upstream, got:\n{resp}"
        );

        // The query string survives too.
        let resp = get_with(proxy_addr, "/items?page=2", &[(SERVICE_HEADER, "billing")]).await;
        assert!(resp.ends_with("/items?page=2"), "got:\n{resp}");

        // The header wins over a first segment naming a different service.
        let resp = get_with(proxy_addr, "/users/1", &[(SERVICE_HEADER, "billing")]).await;
        assert!(resp.ends_with("/users/1"), "got:\n{resp}");

        // A root path is routable with a header, where path routing 404s.
        let resp = get_with(proxy_addr, "/", &[(SERVICE_HEADER, "billing")]).await;
        assert!(resp.contains("200 OK"), "expected 200, got:\n{resp}");

        assert_eq!(
            *seen.lock().unwrap(),
            vec!["billing", "billing", "billing", "billing"],
            "every request resolved the header's service"
        );

        // Header lookup is case-insensitive, as HTTP requires.
        let resp = get_with(proxy_addr, "/ping", &[("X-Encore-Service", "orders")]).await;
        assert!(resp.ends_with("/ping"), "got:\n{resp}");
        assert_eq!(seen.lock().unwrap().last().unwrap(), "orders");

        // A present-but-empty header is a 400, not a silent fall back to
        // routing on "/users" — that would hit the wrong service.
        let resp = get_with(proxy_addr, "/users/1", &[(SERVICE_HEADER, "")]).await;
        assert!(resp.contains("400"), "expected 400, got:\n{resp}");

        let _ = shutdown_tx.send(true);
        let _ = server.await;
    }

    /// A proxy for one service sends it every request as it came: whatever
    /// service the request names, by header or path, its path and `Host`
    /// unchanged, its trace context untouched, and none of the headers that
    /// address the next hop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proxy_for_one_service_sends_it_every_request_as_it_came() {
        let upstream_addr = spawn_echo().await;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (events, mut received) = mpsc::channel(64);
        let proxy = Proxy::new_with_events(
            Arc::new(RecordingResolver {
                addr: upstream_addr,
                seen: seen.clone(),
            }),
            events,
        )
        .for_service("edge");
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server = tokio::spawn(proxy.serve_listener(proxy_addr_listener, shutdown_rx));
        assert!(
            wait_until_listening(proxy_addr, Duration::from_secs(5)).await,
            "proxy did not start listening"
        );

        let traceparent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let resp = get_with(
            proxy_addr,
            "/users/1?page=2",
            &[(SERVICE_HEADER, "billing"), ("traceparent", traceparent)],
        )
        .await;
        assert!(resp.contains("200 OK"), "expected 200, got:\n{resp}");
        assert!(resp.ends_with("/users/1?page=2"), "got:\n{resp}");
        assert!(resp.contains("x-saw-service-header: no"), "{resp}");
        assert!(resp.contains("x-saw-host: localhost"), "{resp}");
        assert_eq!(saw_traceparent(&resp), traceparent, "{resp}");
        assert_eq!(saw_tracestate(&resp), "", "{resp}");
        // A root path, which path routing has no service for.
        let resp = get(proxy_addr, "/").await;
        assert!(resp.contains("200 OK"), "expected 200, got:\n{resp}");
        assert_eq!(*seen.lock().unwrap(), ["edge", "edge"]);

        // Each request is reported as one to the service.
        let Some(ProxyRequestEvent::Started { service, path, .. }) = received.recv().await else {
            panic!("no start reported");
        };
        assert_eq!((service.as_str(), path.as_str()), ("edge", "/users/1"));

        let _ = shutdown_tx.send(true);
        let _ = server.await;
    }

    /// The `traceparent` value the echo upstream received.
    fn saw_traceparent(resp: &str) -> &str {
        resp.lines()
            .find_map(|l| l.strip_prefix("x-saw-traceparent:"))
            .map(str::trim)
            .unwrap_or("")
    }

    /// What [`RecordingTracer`] saw: each call's service and path, the
    /// response bodies and status each span recorded, each span's end
    /// status, and what each recorded of its upstream attempts.
    #[derive(Default)]
    struct Calls {
        started: std::sync::Mutex<Vec<String>>,
        /// Each verdict a span was given, and each broken call counted.
        verdicts: std::sync::Mutex<Vec<Verdict>>,
        broken: std::sync::Mutex<Vec<(Verdict, String)>>,
        response_bodies: std::sync::Mutex<Vec<u8>>,
        exchanged: std::sync::Mutex<Vec<u16>>,
        ended: std::sync::Mutex<Vec<u16>>,
        upstream: std::sync::Mutex<Vec<String>>,
        /// Each hold: the service, the span it is under, and its failure's
        /// `error.type`.
        held: std::sync::Mutex<Vec<String>>,
    }

    struct RecordingTracer(Arc<Calls>);

    struct RecordingSpan(Arc<Calls>);

    impl CallTracer for RecordingTracer {
        fn start(
            &self,
            _req: &RequestHeader,
            service: &str,
            path: &str,
            _client: Option<IpAddr>,
            _received: SystemTime,
        ) -> Option<Box<dyn CallSpan>> {
            self.0
                .started
                .lock()
                .unwrap()
                .push(format!("{service} {path}"));
            Some(Box::new(RecordingSpan(Arc::clone(&self.0))))
        }

        fn start_entry(
            &self,
            _req: &RequestHeader,
            service: &str,
            path: &str,
            _client: Option<IpAddr>,
            _received: SystemTime,
        ) -> Option<Box<dyn CallSpan>> {
            self.0
                .started
                .lock()
                .unwrap()
                .push(format!("entry {service} {path}"));
            Some(Box::new(RecordingSpan(Arc::clone(&self.0))))
        }

        fn count_broken(&self, verdict: Verdict, callee: &str) {
            let broken = (verdict, callee.to_string());
            self.0.broken.lock().unwrap().push(broken);
        }
    }

    impl CallSpan for RecordingSpan {
        fn trace_id(&self) -> String {
            "0af7651916cd43dd8448eb211c80319c".to_string()
        }

        fn inject(&self, upstream: &mut RequestHeader) -> pingora::Result<()> {
            upstream.insert_header(
                "traceparent",
                "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
            )?;
            Ok(())
        }

        fn in_scope(&self, f: &mut dyn FnMut()) {
            f()
        }

        fn request_body(&mut self, _chunk: &[u8]) {}

        fn response_body(&mut self, chunk: &[u8]) {
            self.0
                .response_bodies
                .lock()
                .unwrap()
                .extend_from_slice(chunk);
        }

        fn record_exchange(&mut self, resp: Option<&ResponseHeader>) {
            let status = resp.map_or(0, |r| r.status.as_u16());
            self.0.exchanged.lock().unwrap().push(status);
        }

        fn start_upstream(
            &mut self,
            method: &str,
            service: &str,
            tls: bool,
            authority: &str,
            path_and_query: &str,
        ) {
            let scheme = if tls { "https" } else { "http" };
            self.0.upstream.lock().unwrap().push(format!(
                "{method} {service} {scheme}://{authority}{path_and_query}"
            ));
        }

        fn upstream_response(&mut self, resp: &ResponseHeader) {
            self.0
                .upstream
                .lock()
                .unwrap()
                .push(resp.status.as_u16().to_string());
        }

        fn end_upstream(&mut self, failure: Option<&pingora::Error>) {
            let end = match failure {
                Some(e) => format!("end {}", e.etype().as_str()),
                None => "end".to_string(),
            };
            self.0.upstream.lock().unwrap().push(end);
        }

        fn end(self: Box<Self>, status: u16, _failure: Option<&pingora::Error>) {
            self.0.ended.lock().unwrap().push(status);
        }

        fn propagation(&mut self, verdict: Verdict) {
            self.0.verdicts.lock().unwrap().push(verdict);
        }

        fn held(&self, from: SystemTime, to: SystemTime, failure: Option<&ResolveError>) {
            assert!(from < to);
            self.0
                .held
                .lock()
                .unwrap()
                .push(held("held".to_string(), failure));
        }
    }

    /// A hold as [`Calls`] keeps it: `what`, and the `error.type` of its
    /// failure.
    fn held(what: String, failure: Option<&ResolveError>) -> String {
        match failure {
            Some(err) => format!("{what} {}", err.error_type()),
            None => what,
        }
    }

    /// Starts each service it resolves, taking a while.
    struct Starting {
        addr: SocketAddr,
    }

    #[async_trait]
    impl UpstreamResolver for Starting {
        async fn resolve(&self, _service: &str) -> Result<Upstream, ResolveError> {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(Upstream {
                addr: self.addr,
                host: Some("127.0.0.1".to_string()),
                tls: false,
                started: true,
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_held_for_its_service_to_start_records_the_hold() {
        let upstream = spawn_echo().await;
        let calls = Arc::new(Calls::default());
        let proxy = Proxy::new(Arc::new(Starting { addr: upstream }))
            .with_tracer(Arc::new(RecordingTracer(Arc::clone(&calls))));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(listener, stopped));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        let forwarded = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        // Under the request's span, one a gateway forwards or a call.
        get_with(proxy_addr, "/users/1", &[("traceparent", forwarded)]).await;
        get_with(proxy_addr, "/billing/charge", &[("traceparent", forwarded)]).await;
        assert_eq!(
            *calls.held.lock().unwrap(),
            vec!["held".to_string(), "held".to_string()]
        );
        let _ = shutdown.send(true);
    }

    /// Fails to start each service it resolves, after a while.
    struct NotStarting;

    #[async_trait]
    impl UpstreamResolver for NotStarting {
        async fn resolve(&self, service: &str) -> Result<Upstream, ResolveError> {
            tokio::time::sleep(Duration::from_millis(20)).await;
            Err(ResolveError::Timeout(service.to_string()))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_held_for_a_service_that_did_not_start_records_the_hold() {
        let calls = Arc::new(Calls::default());
        let proxy = Proxy::new(Arc::new(NotStarting))
            .with_tracer(Arc::new(RecordingTracer(Arc::clone(&calls))));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(listener, stopped));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        let forwarded = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        get_with(proxy_addr, "/users/1", &[("traceparent", forwarded)]).await;
        get_with(proxy_addr, "/billing/charge", &[("traceparent", forwarded)]).await;
        assert_eq!(
            *calls.held.lock().unwrap(),
            vec!["held timeout".to_string(), "held timeout".to_string()]
        );
        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn records_every_request_it_hands_a_service() {
        let upstream = spawn_echo().await;
        let calls = Arc::new(Calls::default());
        let (events_tx, mut events) = mpsc::channel(64);
        let proxy = Proxy::new_with_events(Arc::new(FixedResolver { addr: upstream }), events_tx)
            .with_tracer(Arc::new(RecordingTracer(Arc::clone(&calls))));
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(proxy_addr_listener, stopped));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        let forwarded = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        // What a gateway forwards, naming its service.
        let resp = get_with(
            proxy_addr,
            "/users/1",
            &[(SERVICE_HEADER, "users"), ("traceparent", forwarded)],
        )
        .await;
        assert!(
            resp.contains("x-saw-traceparent: 00-0af7651916cd43dd8448eb211c80319c-"),
            "the request's span is the service's parent: {resp}"
        );
        assert_eq!(
            *calls.started.lock().unwrap(),
            vec!["users /users/1".to_string()]
        );
        // Not held: the service was up.
        assert!(calls.held.lock().unwrap().is_empty());
        for _ in 0..100 {
            if !calls.ended.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        calls.started.lock().unwrap().clear();
        calls.ended.lock().unwrap().clear();
        calls.exchanged.lock().unwrap().clear();
        calls.response_bodies.lock().unwrap().clear();
        calls.upstream.lock().unwrap().clear();

        let resp = get_with(
            proxy_addr,
            "/billing/charge?x=1",
            &[("traceparent", forwarded)],
        )
        .await;
        assert!(
            resp.contains("x-saw-traceparent: 00-0af7651916cd43dd8448eb211c80319c-"),
            "the call's span is the service's parent: {resp}"
        );
        assert_eq!(
            *calls.started.lock().unwrap(),
            vec!["billing /charge".to_string()]
        );
        for _ in 0..100 {
            if !calls.ended.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(*calls.ended.lock().unwrap(), vec![200]);
        assert_eq!(*calls.exchanged.lock().unwrap(), vec![200]);
        assert_eq!(*calls.response_bodies.lock().unwrap(), b"/charge?x=1");
        assert_eq!(
            *calls.upstream.lock().unwrap(),
            vec![
                format!("GET billing http://{upstream}/charge?x=1"),
                "200".to_string(),
                "end".to_string(),
            ]
        );

        // The feed has each request's trace, reported before the service is
        // resolved: the call's span continues it.
        let mut started = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let ProxyRequestEvent::Started { trace_id, .. } = ev {
                started.push(trace_id);
            }
        }
        assert_eq!(
            started,
            vec![
                "4bf92f3577b34da6a3ce929d0e0e4736".to_string(),
                "4bf92f3577b34da6a3ce929d0e0e4736".to_string()
            ]
        );
        let _ = shutdown.send(true);
    }

    /// Knows `billing` only.
    struct BillingOnly {
        addr: SocketAddr,
    }

    #[async_trait]
    impl UpstreamResolver for BillingOnly {
        async fn resolve(&self, service: &str) -> Result<Upstream, ResolveError> {
            if service != "billing" {
                return Err(ResolveError::UnknownService(service.to_string()));
            }
            Ok(Upstream {
                addr: self.addr,
                host: Some("127.0.0.1".to_string()),
                tls: false,
                started: false,
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_to_an_unknown_service_is_recorded_under_no_service() {
        let upstream = spawn_echo().await;
        let calls = Arc::new(Calls::default());
        let proxy = Proxy::new(Arc::new(BillingOnly { addr: upstream }))
            .with_tracer(Arc::new(RecordingTracer(Arc::clone(&calls))));
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(proxy_addr_listener, stopped));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        let resp = get_with(proxy_addr, "/ghost/x", &[]).await;
        assert!(resp.contains("404"), "{resp}");
        for _ in 0..100 {
            if !calls.ended.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(*calls.started.lock().unwrap(), vec!["ghost /x".to_string()]);
        assert_eq!(*calls.ended.lock().unwrap(), vec![404]);
        assert!(calls.upstream.lock().unwrap().is_empty(), "never sent");
        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_call_to_a_service_that_refuses_it_ends_its_attempt_failed() {
        // No server can listen on port zero; binding it assigns a nonzero port.
        let upstream = "127.0.0.1:0".parse().unwrap();
        let calls = Arc::new(Calls::default());
        let proxy = Proxy::new(Arc::new(FixedResolver { addr: upstream }))
            .with_tracer(Arc::new(RecordingTracer(Arc::clone(&calls))));
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(proxy_addr_listener, stopped));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        let resp = get_with(proxy_addr, "/billing/charge", &[]).await;
        assert!(resp.contains("502"), "{resp}");
        for _ in 0..100 {
            if !calls.ended.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let attempts = calls.upstream.lock().unwrap().clone();
        assert_eq!(attempts.len(), 2, "{attempts:?}");
        assert_eq!(attempts[0], format!("GET billing http://{upstream}/charge"));
        // The OS can refuse port zero or reject the address; both must end
        // the attempt with the connection error, without an upstream response.
        assert!(attempts[1].starts_with("end "), "{attempts:?}");
        assert_eq!(*calls.ended.lock().unwrap(), vec![502]);
        let _ = shutdown.send(true);
    }

    /// The `tracestate` the echo upstream received.
    fn saw_tracestate(resp: &str) -> &str {
        resp.lines()
            .find_map(|l| l.strip_prefix("x-saw-tracestate:"))
            .map(str::trim)
            .unwrap_or("")
    }

    /// With the check on, every request the proxy hands a service is marked,
    /// and each call between services is judged by its request's mark: one
    /// that lost its context is counted, given its verdict, and reported,
    /// once until the interval is over. A request a gateway forwards carries
    /// the gateway's mark, and is judged propagated.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_the_check_on_calls_are_judged_and_requests_marked() {
        let upstream = spawn_echo().await;
        let calls = Arc::new(Calls::default());
        let (events_tx, mut events) = mpsc::channel(64);
        let proxy = Proxy::new_with_events(Arc::new(FixedResolver { addr: upstream }), events_tx)
            .with_tracer(Arc::new(RecordingTracer(Arc::clone(&calls))))
            .with_propagation_check();
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(proxy_addr_listener, stopped));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        let traceparent = (
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        );
        let field = ("x-encore-meta-ctx-user", "e30");
        let caller = ("x-encore-meta-caller", "api:users.Get");
        // Twice, without its context: reported once.
        for _ in 0..2 {
            let resp = get_with(proxy_addr, "/billing/charge", &[caller, traceparent]).await;
            assert!(resp.contains("200 OK"), "{resp}");
            assert_eq!(saw_tracestate(&resp), "encore=r", "{resp}");
        }
        let kept = [traceparent, ("tracestate", "vendor=1,encore=rc"), field];
        let resp = get_with(proxy_addr, "/billing/charge", &kept).await;
        assert_eq!(saw_tracestate(&resp), "encore=rc,vendor=1", "{resp}");
        let dropped = [traceparent, ("tracestate", "encore=rc")];
        get_with(proxy_addr, "/billing/refund", &dropped).await;
        // What a gateway forwards, with its mark: marked anew.
        let gateway = [traceparent, ("tracestate", "encore=r")];
        let resp = get_with(proxy_addr, "/users/1", &gateway).await;
        assert_eq!(saw_tracestate(&resp), "encore=r", "{resp}");

        for _ in 0..100 {
            if calls.ended.lock().unwrap().len() == 5 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        use Verdict::*;
        assert_eq!(
            *calls.verdicts.lock().unwrap(),
            vec![Detached, Detached, Propagated, ContextDropped, Propagated]
        );
        assert_eq!(
            *calls.broken.lock().unwrap(),
            vec![
                (Detached, "billing".to_string()),
                (Detached, "billing".to_string()),
                (ContextDropped, "billing".to_string()),
            ]
        );
        let mut reports = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let ProxyRequestEvent::PropagationBroken {
                verdict,
                callee,
                caller,
                method,
                path,
                trace_id,
                count,
                ..
            } = ev
            {
                reports.push((verdict, callee, caller, method, path, trace_id, count));
            }
        }
        let trace = "4bf92f3577b34da6a3ce929d0e0e4736".to_string();
        assert_eq!(
            reports,
            vec![
                (
                    Detached,
                    "billing".to_string(),
                    Some("api:users.Get".to_string()),
                    "GET".to_string(),
                    "/charge".to_string(),
                    trace.clone(),
                    1
                ),
                (
                    ContextDropped,
                    "billing".to_string(),
                    None,
                    "GET".to_string(),
                    "/refund".to_string(),
                    trace,
                    1
                ),
            ]
        );
        let _ = shutdown.send(true);
    }

    /// Served on an app port and a calls listener, the proxy judges only the
    /// calls between services, on the calls listener: what the app port
    /// takes comes from outside the app — a browser at a service's URL, a
    /// client at its path — and starts its context, marked as any request a
    /// service is handed and with a span of its own kind, but not judged. A
    /// call names its service by its header or first path segment alone:
    /// the names in hosts are the app port's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_the_calls_listener_judges_what_it_takes() {
        let upstream = spawn_echo().await;
        let calls = Arc::new(Calls::default());
        let (events_tx, mut events) = mpsc::channel(64);
        let router = Router {
            gateway: Arc::new(Target::default()),
            frontend: Arc::new(Target::default()),
        };
        let proxy = Proxy::new_with_events(Arc::new(FixedResolver { addr: upstream }), events_tx)
            .with_tracer(Arc::new(RecordingTracer(Arc::clone(&calls))))
            .with_propagation_check()
            .with_app(Arc::new(router));
        let app_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let app = app_listener.local_addr().unwrap();
        let calls_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let calls_addr = calls_listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listeners(app_listener, calls_listener, stopped, None));
        assert!(wait_until_listening(app, Duration::from_secs(5)).await);
        assert!(wait_until_listening(calls_addr, Duration::from_secs(5)).await);

        // From outside, no `traceparent`: by the name in the host, and by
        // the path.
        let resp = get_at(app, "svc.localhost:4000", "/hello", "").await;
        assert!(resp.contains("200 OK"), "{resp}");
        assert_eq!(saw_tracestate(&resp), "encore=r", "{resp}");
        let resp = get_with(app, "/billing/charge", &[]).await;
        assert!(resp.contains("200 OK"), "{resp}");
        assert_eq!(saw_tracestate(&resp), "encore=r", "{resp}");
        // Calls between services without one.
        let resp = get_with(calls_addr, "/billing/charge", &[]).await;
        assert!(resp.contains("200 OK"), "{resp}");
        let resp = get_at(calls_addr, "svc.localhost:4000", "/hello", "").await;
        assert!(resp.contains("200 OK"), "{resp}");

        for _ in 0..100 {
            if calls.ended.lock().unwrap().len() == 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            *calls.started.lock().unwrap(),
            vec![
                "entry svc /hello".to_string(),
                "entry billing /charge".to_string(),
                "billing /charge".to_string(),
                "hello /".to_string(),
            ]
        );
        use Verdict::*;
        assert_eq!(*calls.verdicts.lock().unwrap(), vec![Untraced, Untraced]);
        assert_eq!(
            *calls.broken.lock().unwrap(),
            vec![
                (Untraced, "billing".to_string()),
                (Untraced, "hello".to_string()),
            ]
        );
        let mut reported = Vec::new();
        while let Ok(ev) = events.try_recv() {
            if let ProxyRequestEvent::PropagationBroken { callee, path, .. } = ev {
                reported.push(format!("{callee} {path}"));
            }
        }
        assert_eq!(reported, vec!["billing /charge", "hello /"]);
        let _ = shutdown.send(true);
    }

    /// With the check off, nothing is added to what a service is handed, and
    /// nothing judged.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_the_check_off_nothing_is_judged_or_marked() {
        let upstream = spawn_echo().await;
        let calls = Arc::new(Calls::default());
        let (events_tx, mut events) = mpsc::channel(64);
        let proxy = Proxy::new_with_events(Arc::new(FixedResolver { addr: upstream }), events_tx)
            .with_tracer(Arc::new(RecordingTracer(Arc::clone(&calls))));
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(proxy_addr_listener, stopped));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        let resp = get(proxy_addr, "/billing/charge").await;
        assert_eq!(saw_tracestate(&resp), "", "{resp}");
        let resp = get_with(proxy_addr, "/users/1", &[]).await;
        assert_eq!(saw_tracestate(&resp), "", "{resp}");
        assert!(calls.verdicts.lock().unwrap().is_empty());
        assert!(calls.broken.lock().unwrap().is_empty());
        while let Ok(ev) = events.try_recv() {
            assert!(
                !matches!(ev, ProxyRequestEvent::PropagationBroken { .. }),
                "{ev:?}"
            );
        }
        let _ = shutdown.send(true);
    }

    /// An upstream over TLS gets a TLS handshake naming its host: pingora's
    /// rustls connector is built, with a crypto provider, and used. The
    /// upstream here hangs up after the hello, so the call fails; that the
    /// hello was well formed is the point.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connects_to_a_tls_upstream_over_tls() {
        struct Tls(SocketAddr);

        #[async_trait]
        impl UpstreamResolver for Tls {
            async fn resolve(&self, _service: &str) -> Result<Upstream, ResolveError> {
                Ok(Upstream {
                    addr: self.0,
                    host: Some("billing.example".to_string()),
                    tls: true,
                    started: false,
                })
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = listener.local_addr().unwrap();
        let (hello_tx, hello) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            buf.truncate(n);
            let _ = hello_tx.send(buf);
        });

        let proxy = Proxy::new(Arc::new(Tls(upstream)));
        let proxy_addr_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_addr_listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(proxy_addr_listener, stopped));
        assert!(wait_until_listening(proxy_addr, Duration::from_secs(5)).await);

        let resp = get(proxy_addr, "/billing/charge").await;
        assert!(resp.contains("502"), "{resp}");
        let hello = tokio::time::timeout(Duration::from_secs(5), hello)
            .await
            .expect("the upstream is dialled")
            .unwrap();
        // A TLS handshake record, holding a ClientHello.
        assert_eq!(hello.first(), Some(&0x16), "{hello:?}");
        assert_eq!(hello.get(5), Some(&0x01), "{hello:?}");
        // With the upstream's host as its SNI.
        assert!(
            hello.windows(15).any(|w| w == b"billing.example"),
            "{hello:?}"
        );
        let _ = shutdown.send(true);
    }

    #[test]
    fn a_redirect_is_given_back_the_prefix_taken_off() {
        let host = Some("localhost:4000");
        assert_eq!(location_under("/login", "/api", host), "/api/login");
        assert_eq!(
            location_under("http://localhost:4000/login?x=1", "/api", host),
            "http://localhost:4000/api/login?x=1"
        );
        assert_eq!(
            location_under("http://localhost:4000", "/api", host),
            "http://localhost:4000/api/"
        );
        // Elsewhere, or relative to the page: left as it is.
        for location in ["https://example.com/login", "//example.com/x", "next"] {
            assert_eq!(location_under(location, "/api", host), location);
        }
    }

    /// A server answering every request with `head` (status line and
    /// headers, without the blank line) and `body`.
    async fn spawn_fixed(head: &'static str, body: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let resp = format!(
                        "{head}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        addr
    }

    /// A [`ForwardTarget`] answering with fixed addresses, which records
    /// what it is told.
    #[derive(Default)]
    struct Target {
        addrs: Vec<SocketAddr>,
        /// Answered when asked again for an unreachable port.
        again: Vec<SocketAddr>,
        asked: std::sync::Mutex<Vec<Option<u16>>>,
        refused: std::sync::Mutex<Vec<(u16, String)>>,
        open: Arc<AtomicU64>,
    }

    struct Open(Arc<AtomicU64>);
    impl Drop for Open {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl ForwardTarget for Target {
        async fn resolve(&self, unreachable: Option<u16>) -> Result<Vec<SocketAddr>, String> {
            self.asked.lock().unwrap().push(unreachable);
            match (unreachable, self.addrs.is_empty()) {
                (_, true) => Err("web failed to start: boom".to_string()),
                (None, false) => Ok(self.addrs.clone()),
                (Some(_), false) => Ok(self.again.clone()),
            }
        }
        fn open(&self) -> Box<dyn Send + Sync> {
            self.open.fetch_add(1, Ordering::SeqCst);
            Box::new(Open(self.open.clone()))
        }
        fn refused(&self, status: u16, body: &[u8]) {
            let body = String::from_utf8_lossy(body).into_owned();
            self.refused.lock().unwrap().push((status, body));
        }
    }

    /// Routes `svc.localhost` to service `svc` with its host, `/gw/…` to
    /// `gateway` with `/gw` taken off, `web.localhost` to `frontend`, and
    /// answers `/` itself.
    struct Router {
        gateway: Arc<Target>,
        frontend: Arc<Target>,
    }

    #[async_trait]
    impl AppRouter for Router {
        async fn route(&self, req: &AppRequest) -> AppRoute {
            let host = req.host.as_deref().unwrap_or_default();
            if host.starts_with("svc.localhost") {
                return AppRoute::Service {
                    name: "svc".into(),
                    path: req.path.clone(),
                    keep_host: true,
                };
            }
            if host.starts_with("web.localhost") {
                return AppRoute::Forward(Forward {
                    name: "web".into(),
                    target: self.frontend.clone(),
                    path: req.path.clone(),
                    prefix: None,
                });
            }
            if let Some(rest) = req.path.strip_prefix("/gw") {
                return AppRoute::Forward(Forward {
                    name: "gw".into(),
                    target: self.gateway.clone(),
                    path: if rest.is_empty() {
                        "/".into()
                    } else {
                        rest.into()
                    },
                    prefix: Some("/gw".into()),
                });
            }
            if req.path == "/" {
                return AppRoute::Respond(AppResponse {
                    status: 200,
                    content_type: "application/json",
                    body: format!("{{\"json\":{}}}", req.accept.contains("json")),
                });
            }
            // By path: its first segment names the service, which is sent
            // the rest.
            let (name, rest) = req
                .path
                .trim_start_matches('/')
                .split_once('/')
                .unwrap_or((req.path.trim_start_matches('/'), ""));
            AppRoute::Service {
                name: name.into(),
                path: format!("/{rest}"),
                keep_host: false,
            }
        }
    }

    async fn start_app(service: SocketAddr, router: Router) -> (SocketAddr, watch::Sender<bool>) {
        let proxy =
            Proxy::new(Arc::new(FixedResolver { addr: service })).with_app(Arc::new(router));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, stopped) = watch::channel(false);
        tokio::spawn(proxy.serve_listener(listener, stopped));
        assert!(wait_until_listening(addr, Duration::from_secs(5)).await);
        (addr, shutdown)
    }

    /// Sends `target` to `addr` with `host` as its `Host`.
    async fn get_at(addr: SocketAddr, host: &str, target: &str, extra: &str) -> String {
        let mut conn = TcpStream::connect(addr).await.unwrap();
        let req =
            format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n{extra}connection: close\r\n\r\n");
        conn.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).await.unwrap();
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_app_port_routes_as_its_router_says() {
        let echo = spawn_echo().await;
        let redirect = spawn_fixed("HTTP/1.1 302 Found\r\nlocation: /login", "").await;
        // Nothing listens on the first: the second is tried.
        let gone = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let gateway = Arc::new(Target {
            addrs: vec![gone, echo],
            ..Default::default()
        });
        let frontend = Arc::new(Target {
            addrs: vec![redirect],
            ..Default::default()
        });
        let (addr, shutdown) = start_app(
            echo,
            Router {
                gateway: gateway.clone(),
                frontend: frontend.clone(),
            },
        )
        .await;

        // By host: the path whole, and the host as it came.
        let resp = get_at(addr, "svc.localhost:4000", "/users/1?x=2", "").await;
        assert!(resp.ends_with("/users/1?x=2"), "{resp}");
        assert!(resp.contains("x-saw-host: svc.localhost:4000"), "{resp}");

        // A gateway by path: its segment taken off, the host kept, and no
        // service header or propagation mark added.
        let resp = get_at(addr, "localhost:4000", "/gw/orders?y=1", "").await;
        assert!(resp.ends_with("/orders?y=1"), "{resp}");
        assert!(resp.contains("x-saw-host: localhost:4000"), "{resp}");
        assert!(resp.contains("x-saw-tracestate: \r\n"), "{resp}");
        assert_eq!(*gateway.asked.lock().unwrap(), vec![None]);

        // A frontend's redirect, sent whole, is left as it is.
        let resp = get_at(addr, "web.localhost:4000", "/", "").await;
        assert!(resp.starts_with("HTTP/1.1 302"), "{resp}");
        assert!(
            resp.to_lowercase().contains("location: /login\r\n"),
            "{resp}"
        );

        // Answered here.
        let resp = get_at(addr, "localhost:4000", "/", "accept: application/json\r\n").await;
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(resp.ends_with("{\"json\":true}"), "{resp}");

        // Anything naming its service is routed as ever, past the router.
        let resp = get_at(
            addr,
            "web.localhost:4000",
            "/a",
            "x-encore-service: svc\r\n",
        )
        .await;
        assert!(resp.ends_with("/a"), "{resp}");
        assert!(resp.contains("x-saw-host: 127.0.0.1"), "{resp}");

        // Counted out once done.
        assert_eq!(gateway.open.load(Ordering::SeqCst), 0);
        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_redirect_from_a_server_reached_by_path_stays_under_it() {
        let redirect = spawn_fixed("HTTP/1.1 302 Found\r\nlocation: /login", "").await;
        let gateway = Arc::new(Target {
            addrs: vec![redirect],
            ..Default::default()
        });
        let (addr, shutdown) = start_app(
            redirect,
            Router {
                gateway,
                frontend: Arc::new(Target::default()),
            },
        )
        .await;
        let resp = get_at(addr, "localhost:4000", "/gw/account", "").await;
        assert!(
            resp.to_lowercase().contains("location: /gw/login\r\n"),
            "{resp}"
        );
        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_gone_is_resolved_again_and_one_failing_says_why() {
        let echo = spawn_echo().await;
        let gone = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let frontend = Arc::new(Target {
            addrs: vec![gone],
            again: vec![echo],
            ..Default::default()
        });
        let (addr, shutdown) = start_app(
            echo,
            Router {
                gateway: Arc::new(Target::default()),
                frontend: frontend.clone(),
            },
        )
        .await;
        let resp = get_at(addr, "web.localhost:4000", "/app.js", "").await;
        assert!(resp.ends_with("/app.js"), "{resp}");
        assert_eq!(
            *frontend.asked.lock().unwrap(),
            vec![None, Some(gone.port())]
        );

        // One with nothing to send it to: a 502 saying why.
        let resp = get_at(addr, "localhost:4000", "/gw/x", "").await;
        assert!(resp.starts_with("HTTP/1.1 502"), "{resp}");
        assert!(resp.ends_with("web failed to start: boom\n"), "{resp}");
        let _ = shutdown.send(true);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_error_response_is_reported_to_its_target() {
        let blocked = spawn_fixed(
            "HTTP/1.1 403 Forbidden\r\ncontent-type: text/plain",
            "Blocked request. This host (\"web.localhost\") is not allowed.",
        )
        .await;
        let frontend = Arc::new(Target {
            addrs: vec![blocked],
            ..Default::default()
        });
        let (addr, shutdown) = start_app(
            blocked,
            Router {
                gateway: Arc::new(Target::default()),
                frontend: frontend.clone(),
            },
        )
        .await;
        let resp = get_at(addr, "web.localhost:4000", "/", "").await;
        assert!(resp.starts_with("HTTP/1.1 403"), "{resp}");
        let refused = frontend.refused.lock().unwrap().clone();
        assert_eq!(refused.len(), 1);
        assert_eq!(refused[0].0, 403);
        assert!(refused[0].1.starts_with("Blocked request"), "{refused:?}");
        let _ = shutdown.send(true);
    }

    /// A request sent whole to another server upgrades as one to a service
    /// does: a dev server's hot-reload socket passes through.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_forwarded_request_upgrades() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).to_lowercase();
            assert!(head.contains("host: web.localhost:4000"), "{head}");
            stream
                .write_all(b"HTTP/1.1 101 Switching Protocols\r\nupgrade: websocket\r\nconnection: upgrade\r\n\r\n")
                .await
                .unwrap();
            loop {
                let n = match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                if stream.write_all(&buf[..n]).await.is_err() {
                    break;
                }
            }
        });
        let frontend = Arc::new(Target {
            addrs: vec![upstream],
            ..Default::default()
        });
        let (addr, shutdown) = start_app(
            upstream,
            Router {
                gateway: Arc::new(Target::default()),
                frontend: frontend.clone(),
            },
        )
        .await;
        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(
            b"GET /@vite/hmr HTTP/1.1\r\nHost: web.localhost:4000\r\nconnection: Upgrade\r\nupgrade: websocket\r\nsec-websocket-key: dGVzdA==\r\nsec-websocket-version: 13\r\n\r\n",
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut head = Vec::new();
            let mut buf = [0u8; 1024];
            while !String::from_utf8_lossy(&head).contains("\r\n\r\n") {
                let n = conn.read(&mut buf).await.unwrap();
                assert!(n > 0, "closed before the 101");
                head.extend_from_slice(&buf[..n]);
            }
            assert!(String::from_utf8_lossy(&head).contains("101"));
            // Open for as long as the socket is.
            assert_eq!(frontend.open.load(Ordering::SeqCst), 1);
            conn.write_all(b"hmr").await.unwrap();
            let mut echoed = Vec::new();
            while echoed.len() < 3 {
                let n = conn.read(&mut buf).await.unwrap();
                assert!(n > 0, "closed before the echo");
                echoed.extend_from_slice(&buf[..n]);
            }
            assert_eq!(&echoed, b"hmr");
        })
        .await
        .expect("upgrade round-trip timed out");
        let _ = shutdown.send(true);
    }

    /// A gRPC call over HTTP/2 to the service the app port routes it to, as
    /// `uri` names it, with `headers`: the authority and path the service saw.
    async fn grpc_through_app_port(uri: &str, headers: &[(&str, &str)]) -> (String, String) {
        use std::sync::Mutex;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
        let service_seen = seen.clone();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut conn = h2::server::handshake(stream).await.unwrap();
            while let Some(accepted) = conn.accept().await {
                let service_seen = service_seen.clone();
                tokio::spawn(async move {
                    let (request, mut respond) = accepted.unwrap();
                    let authority = request
                        .uri()
                        .authority()
                        .map(|a| a.to_string())
                        .unwrap_or_default();
                    *service_seen.lock().unwrap() =
                        Some((authority, request.uri().path().to_string()));
                    let response = http::Response::builder()
                        .status(200)
                        .header("content-type", "application/grpc")
                        .body(())
                        .unwrap();
                    let mut send = respond.send_response(response, false).unwrap();
                    let mut trailers = http::HeaderMap::new();
                    trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                    send.send_trailers(trailers).unwrap();
                });
            }
        });
        let (addr, shutdown) = start_app(
            service,
            Router {
                gateway: Arc::new(Target::default()),
                frontend: Arc::new(Target::default()),
            },
        )
        .await;

        tokio::time::timeout(Duration::from_secs(10), async {
            let tcp = TcpStream::connect(addr).await.unwrap();
            let (client, connection) = h2::client::handshake(tcp).await.unwrap();
            tokio::spawn(async move {
                let _ = connection.await;
            });
            let mut client = client.ready().await.unwrap();
            let mut request = http::Request::builder()
                .method(http::Method::POST)
                .uri(uri)
                .header("content-type", "application/grpc")
                .header("te", "trailers");
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let (response, mut body) = client
                .send_request(request.body(()).unwrap(), false)
                .unwrap();
            body.send_data(bytes::Bytes::from_static(b"\x00\x00\x00\x00\x00"), true)
                .unwrap();
            let response = response.await.expect("the call reaches the service");
            assert_eq!(response.status(), 200);
            let trailers = response.into_body().trailers().await.unwrap();
            assert_eq!(
                trailers.expect("grpc trailers").get("grpc-status").unwrap(),
                "0"
            );
        })
        .await
        .unwrap_or_else(|_| panic!("gRPC to {uri} timed out"));
        let _ = shutdown.send(true);
        let seen = seen.lock().unwrap().clone();
        seen.expect("the service saw the call")
    }

    /// A gRPC call reaches its service by any of the app port's routes, over
    /// HTTP/2 all the way, whose host is the request's authority (it has no
    /// `Host`). By the name in its host (`svc.localhost`) or the routing
    /// header, its URI goes on as it came; by path, the service's segment is
    /// taken off, and the service's host is its authority, as it is its
    /// `Host`. None arrives with no authority, which an HTTP/2 server resets.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_app_port_routes_grpc_every_way() {
        let method = "/greet.Greeter/SayHello";
        assert_eq!(
            grpc_through_app_port(&format!("http://svc.localhost:4000{method}"), &[]).await,
            ("svc.localhost:4000".to_string(), method.to_string()),
            "by host"
        );
        assert_eq!(
            grpc_through_app_port(
                &format!("http://localhost:4000{method}"),
                &[(SERVICE_HEADER, "svc")]
            )
            .await,
            ("127.0.0.1".to_string(), method.to_string()),
            "by the routing header"
        );
        assert_eq!(
            grpc_through_app_port(&format!("http://localhost:4000/svc{method}"), &[]).await,
            ("127.0.0.1".to_string(), method.to_string()),
            "by path"
        );
    }
}
