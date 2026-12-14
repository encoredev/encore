//! The external listener: public requests, calls from other containers,
//! requests from the platform, Pub/Sub pushes, and healthz.
//!
//! A public request served here has an edge span ([`crate::edge`]), started
//! once the request is known to be public, back-dated to its arrival, under its
//! gateway's name: with its headers and bodies when its service is in this
//! container, or the gateway answers it itself, and with neither when it is
//! sent on to another container, whose external listener records it again,
//! under the service's name. A preflight the gateway allows has none. A
//! request from the platform for a service here has one under the service's
//! name; one for a service elsewhere has none here, and is recorded at that
//! container's gateway. Every other request addressed to a service
//! (`x-encore-service`) has the span of a request handed to that service:
//! the app's, continuing its caller's trace; refused, decided as at the edge,
//! under the service it names. A push has none: one for a service here is
//! taken here ([`super::push`]), and one for a service elsewhere relayed
//! there. Each attempt to send a request with a span on has a client span
//! under it. The response to a request with a span here names its trace in
//! [`edge::TRACE_ID_HEADER`], whatever the service sent.
//!
//! With the propagation check on, a public request, a verified call, or a
//! request from the platform, handed to a service here, is marked as the
//! request that service handles ([`EdgeTracer::mark`]).
//!
//! A public, routed request runs its gateway's Middleware
//! ([`crate::middleware`]); nothing else does. The Request Context fields
//! they set are written after the client's call metadata is stripped, so the
//! mark and, for a request relayed to another container, the signature
//! cover them.
//!
//! A public request for a gateway its program serves ([`Serving::Program`])
//! is passed to the program as it came: the listener is its front. It keeps
//! its path, `Host` and protocol, gains the client's address in
//! [`CLIENT_IP_HEADER`], and has no span, CORS or Middleware here: the
//! program records and applies its own. Its request log line is the
//! program's, but for a request the front fails, which it logs. A program
//! that cannot be reached is answered for, 503, with nothing of its gateway's
//! CORS policy, which only the program knows.
//!
//! In a gateway program (ADR 0002), the listener serves the program's one
//! gateway, and has the signing service sign and verify ([`Signing`]). On the
//! container's external port it serves all the above, as the edge would
//! there. Behind the front, on its socket ([`super::behind_front`]), it takes
//! only its gateway's public requests, from the front, whose client address
//! in [`CLIENT_IP_HEADER`] it trusts as the request's; anywhere else that
//! header is a client's, and ignored.
//!
//! A public request's host picks its gateway: the host a proxy in front
//! says it was first sent to (`x-forwarded-host`), and when that picks none,
//! `Host`, so a config naming only the container's own host still serves
//! behind a proxy that names another. Choosing among an app's gateways by a
//! header the client could set grants nothing the client could not have by
//! sending the request to that gateway's own hostname.
//!
//! A gateway another container serves is picked as a hosted one is, by the
//! origins its service discovery entry lists, after the hosted ones. Its
//! public requests are relayed to that container as they came, but for
//! call metadata, which no client may set, and with the host they were sent
//! to in `x-forwarded-host`, the client's address in [`CLIENT_IP_HEADER`]
//! and the gateway in `x-encore-gateway`, all signed with the gateway's
//! method. They have no span, CORS or Middleware here. The serving gateway
//! verifies the signature and decides head sampling from the matched route,
//! continuing the original client's trace context if present.
//! A relayed request is never relayed on: one for a gateway that does not run
//! where it was sent is refused, as the containers' service discovery
//! disagrees.
//!
//! A host no origin matches, with no catch-all gateway to take it, is
//! refused as misdirected (421).
//!
//! No frontend is picked by its host (gateway ADR 0008): a public request
//! reaches a service hosting one through a gateway whose routes reach it, as
//! it reaches any service. `x-encore-frontend`, which gateways before that
//! relayed a frontend's requests with, names nothing here, and no hop is
//! sent one a client set.
//!
//! A call from another container names its service in `x-encore-service`.
//! Verified, it is the app's: it goes to that service, which must run here
//! (421 otherwise), with the caller it names. Under `noop`, a call that is
//! not signed is the app's too where the public does not reach this
//! container ([`Tables::takes_public_requests`]): its network vouches for
//! the caller, as it did for v1's services (ADR 0007). It goes as a verified
//! one does. Where the public does reach it, an unsigned call is a public
//! request, routed by its host and path, without its caller's identity, as
//! v1's gateway never trusted `noop`. A call, signed or not, goes without the
//! headers of a cron job's run: only the platform's signature vouches for
//! one, and a call's signature is the calling container's.
//!
//! A request carrying `x-encore-auth` is from the platform — a cron job, the
//! dashboard — or refused. Verified, it goes to the service its
//! `x-encore-service` names, which it must, at any path, and the service sees
//! the platform as its caller. The signature covers the service, so a
//! captured request cannot be sent to another one. One for a service
//! elsewhere is relayed to its container's gateway as it came, signature
//! included, marked with [`RELAYED_HEADER`]: that gateway verifies it,
//! records it, and serves it only for a service it runs. After verification,
//! sampling follows [`crate::edge`]'s platform policy: force only with
//! `x-encore-force-trace-sample: true`, else inherit valid parent flags or use
//! local head rules. Cron headers do not affect sampling. Only the
//! gateway that verified its signature names the platform as a service's
//! caller: a call from another container naming it is passed on without its
//! caller.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use encore_pubsub_push::Answer;
use encore_reqauth::platform;
use encore_runtime_proxy::SERVICE_HEADER;
use encore_telemetry::opentelemetry::Context;
use http::header;
use pingora::ErrorType;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::{FailToProxy, ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;
use tokio_util::task::task_tracker::{TaskTracker, TaskTrackerToken};

use super::auth::{self, Signer, Signing, Verdict};
use super::forward::{self, FRONTEND_HEADER, Forward, GATEWAY_HEADER};
use super::health;
use super::push;
use super::relay_ids::{RELAY_ID_HEADER, RelayIds};
use super::tables::{HostedGateway, Picked, Serving, Tables};
use crate::CLIENT_IP_HEADER;
use crate::edge::{self, Capture, EdgeSpan, EdgeTracer, rejection};
use crate::grpc_web;
use crate::middleware::hosted::{Arrival, Hosted};
use crate::router::{Matched, RouteMiss};

const HEALTHZ_PATH: &str = "/__encore/healthz";

/// A caller-supplied correlation id, logged clamped, as the local-run gateway
/// does.
const CORRELATION_ID_HEADER: &str = "x-correlation-id";
const CORRELATION_ID_MAX: usize = 64;

/// What a refused call from another container is told. Why it was refused is
/// for the request log, not for whoever sent it.
const REFUSED: &str = "the call's credentials were refused";

/// What a request for a gateway whose program cannot be reached is told.
const PROGRAM_UNAVAILABLE: &str = "the gateway is starting or unavailable";

/// How long connecting to a gateway program's socket may take. A program
/// that is up accepts at once; a socket nothing listens on refuses at once.
#[cfg(unix)]
const PROGRAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// What a request with a platform signature that does not verify is told.
const PLATFORM_REFUSED: &str = "the request's platform signature was refused";

/// Marks a request from the platform a gateway relayed: the gateway it
/// reaches serves it only for a service it runs, never relaying it on. Anyone
/// can set it, which only keeps their own request from being relayed.
const RELAYED_HEADER: &str = "x-encore-relayed";

pub(super) struct External {
    pub tables: Arc<Tables>,
    pub identity: health::Identity,
    pub draining: Arc<AtomicBool>,
    pub workers: health::WorkerHealth,
    /// The check of the container's egress, if the config asks for one.
    pub egress: Option<health::EgressCheck>,
    /// Holds every request until it has been logged, so stopping can wait
    /// for the requests in flight.
    pub in_flight: TaskTracker,
    pub edge: EdgeTracer,
    pub push: Arc<encore_pubsub_push::Pusher>,
    /// Who signs and verifies the calls between containers.
    pub signing: Arc<Signing>,
    /// The relays it sends, and those it has served, each once.
    pub relay_ids: Arc<RelayIds>,
    /// Whether this is a gateway program's socket behind the front, which
    /// takes its gateway's public requests only, from the front.
    pub behind_front: bool,
}

impl External {
    /// Starts the edge span of a public request, routed to `matched` when
    /// known, recording what `capture` says.
    fn start_edge(
        &self,
        session: &Session,
        ctx: &mut ExternalCtx,
        matched: Option<Matched<'_>>,
        capture: Capture,
    ) {
        let received = ctx.received.unwrap_or_else(SystemTime::now);
        let req = session.req_header();
        let route = matched.map(|m| m.route);
        let service = matched.map(|m| m.service);
        let gateway = ctx.gateway(&self.tables);
        let edge = self.edge.start(
            req,
            ctx.client_ip,
            received,
            route,
            gateway,
            service,
            capture,
            ctx.service_path.as_deref(),
        );
        ctx.edge = Some(edge);
    }

    /// Starts the span of a verified request from the platform for
    /// `service`, which runs here.
    fn start_platform(&self, session: &Session, ctx: &mut ExternalCtx, service: &str) {
        let received = ctx.received.unwrap_or_else(SystemTime::now);
        let req = session.req_header();
        let span = self
            .edge
            .start_platform(req, service, ctx.client_ip, received);
        ctx.edge = Some(span);
    }

    /// Starts the span of a verified call from another container for
    /// `service`.
    fn start_call(&self, session: &Session, ctx: &mut ExternalCtx, service: &str) {
        let received = ctx.received.unwrap_or_else(SystemTime::now);
        let req = session.req_header();
        let span = self
            .edge
            .start_call(req, service, req.uri.path(), ctx.client_ip, received);
        ctx.edge = Some(span);
    }

    /// Starts a request's span under the gateway when its caller is refused.
    fn refuse(&self, session: &Session, ctx: &mut ExternalCtx, error_type: &'static str) {
        let received = ctx.received.unwrap_or_else(SystemTime::now);
        let mut span = self
            .edge
            .start_refused(session.req_header(), ctx.client_ip, received);
        span.reject(error_type);
        ctx.edge = Some(span);
    }

    /// The address of the client that sent the request on `session`: its
    /// peer's, or behind the front, the one the front names.
    fn client_ip(&self, session: &Session) -> Option<IpAddr> {
        if self.behind_front {
            return session
                .req_header()
                .headers
                .get(CLIENT_IP_HEADER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse().ok());
        }
        session
            .client_addr()
            .and_then(|a| a.as_inet())
            .map(|a| a.ip())
    }

    /// Serves a public request through the hosted gateway at `index`, the
    /// one its host picked; none when no gateway serves its host.
    async fn public(
        &self,
        session: &mut Session,
        ctx: &mut ExternalCtx,
        index: Option<usize>,
    ) -> pingora::Result<bool> {
        let tables = &*self.tables;
        let Some(index) = index else {
            // No origin is this host, and no gateway is the catch-all.
            self.reject(session, ctx, rejection::HOST_NOT_FOUND);
            forward::respond_error(
                session,
                ctx.edge.as_ref(),
                421,
                "not_found",
                "nothing in this app is reached at this host",
                |_, _| Ok(()),
            )
            .await?;
            return Ok(true);
        };
        let gateway = &tables.gateways[index];
        match &gateway.serving {
            Serving::Here => {}
            Serving::Program(socket) => {
                ctx.kind = Some(Kind::Fronted {
                    gateway: index,
                    socket: socket.clone(),
                });
                return Ok(false);
            }
            Serving::MissingProgram => {
                ctx.kind = Some(Kind::Fronted {
                    gateway: index,
                    socket: PathBuf::new(),
                });
                ctx.refusal = Some(
                    "the gateway has code, and its program does not run in this container"
                        .to_string(),
                );
                forward::respond_error(
                    session,
                    ctx.edge.as_ref(),
                    503,
                    "unavailable",
                    PROGRAM_UNAVAILABLE,
                    |_, _| Ok(()),
                )
                .await?;
                return Ok(true);
            }
        }
        ctx.kind = Some(Kind::Public {
            gateway: index,
            service: None,
        });

        if let Err(detail) = crate::websocket::unpack_headers(session.req_header_mut()) {
            session.set_keepalive(None);
            self.reject(session, ctx, rejection::INVALID_REQUEST);
            forward::respond_error(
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

        // A preflight asks what the *gateway* permits, so it is answered here,
        // unless the gateway's CORS is off: then it is the service's, and
        // routed as any request (gateway ADR 0006). One the policy allows is
        // not recorded.
        if session.req_header().method == http::Method::OPTIONS && gateway.cors.is_on() {
            let mut resp = ResponseHeader::build(200, None)?;
            let applied = gateway.cors.set_headers(session.req_header(), &mut resp);
            if applied.is_err() {
                self.start_edge(session, ctx, None, Capture::Exchange);
            } else if !crate::cors::allowed(session.req_header(), &resp) {
                self.reject(session, ctx, rejection::CORS_REJECTED);
            }
            crate::cors::explain(session.req_header(), &resp, &applied?, ctx.edge.as_ref());
            resp.insert_header(header::CONTENT_LENGTH, 0)?;
            if let Some(edge) = &ctx.edge {
                edge.name_trace(&mut resp)?;
            }
            session.write_response_header(Box::new(resp), true).await?;
            return Ok(true);
        }

        // Refused or normalized per the gateway's path policy so services read
        // the same path its routes and Middleware match (ADR 0009).
        match crate::request_path::prepare(session.req_header().uri.path(), gateway.paths) {
            Ok(std::borrow::Cow::Borrowed(_)) => {}
            Ok(std::borrow::Cow::Owned(normalized)) => {
                crate::set_request_path(session.req_header_mut(), &normalized)?;
                ctx.path = normalized;
            }
            Err(why) => {
                self.reject(session, ctx, rejection::INVALID_REQUEST);
                forward::respond_error(
                    session,
                    ctx.edge.as_ref(),
                    400,
                    "invalid_argument",
                    why,
                    |req, resp| gateway.cors.apply(req, resp, ctx.edge.as_ref()),
                )
                .await?;
                return Ok(true);
            }
        }

        // An unsafe request a page of another origin sent (ADR 0010).
        if let Some(why) = gateway.csrf.refusal(
            session.req_header(),
            &ctx.path,
            ctx.host.as_deref(),
            &gateway.cors,
        )? {
            self.reject(session, ctx, rejection::CORS_REJECTED);
            crate::csrf::refuse(session, ctx.edge.as_ref(), &gateway.cors, &why).await?;
            return Ok(true);
        }

        match crate::route(&gateway.router, &gateway.cors, &ctx.method, &ctx.path) {
            Ok(routed) => {
                ctx.kind = Some(Kind::Public {
                    gateway: index,
                    service: Some(routed.service.to_string()),
                });
                ctx.service_path = routed.service_path.clone();
                // Recorded with its exchange where its service's rules are
                // known: here, or by the container it is sent on to.
                let capture = if tables.local.contains(routed.service) {
                    Capture::Exchange
                } else {
                    Capture::Nothing
                };
                self.start_edge(session, ctx, Some(routed.matched()), capture);
                // A page's WebSocket, which no browser holds to the policy.
                if let Some(why) = crate::websocket::origin_refusal(
                    session.req_header(),
                    ctx.host.as_deref(),
                    &gateway.cors,
                )? {
                    if let Some(edge) = ctx.edge.as_mut() {
                        edge.reject(rejection::CORS_REJECTED);
                    }
                    crate::websocket::refuse(session, ctx.edge.as_ref(), &gateway.cors, &why)
                        .await?;
                    return Ok(true);
                }
                let arrival = Arrival {
                    gateway: &gateway.name,
                    host: ctx.host.as_deref(),
                    client_ip: ctx.client_ip,
                    received: ctx.received,
                    started: ctx.start,
                };
                ctx.middleware
                    .request(
                        &gateway.middleware,
                        &routed,
                        session,
                        arrival,
                        ctx.edge.as_mut(),
                        &gateway.cors,
                    )
                    .await
            }
            Err(miss) => {
                self.reject(session, ctx, edge::route_miss(miss));
                // As the SDK answers them.
                let (code, message) = match miss {
                    RouteMiss::UnknownPath => ("not_found", "endpoint not found"),
                    RouteMiss::MethodNotAllowed => ("invalid_argument", "method not allowed"),
                };
                forward::respond_error(
                    session,
                    ctx.edge.as_ref(),
                    miss.status(),
                    code,
                    message,
                    |req, resp| gateway.cors.apply(req, resp, ctx.edge.as_ref()),
                )
                .await?;
                Ok(true)
            }
        }
    }

    /// Serves a request carrying `x-encore-auth` as one from the platform,
    /// for `service`, the one its `x-encore-service` names, in ascii: here
    /// when it runs here, else relayed to its container as it came. Refused
    /// when it does not verify, names no service the app has, or was relayed
    /// here for a service that runs elsewhere.
    async fn platform(
        &self,
        session: &mut Session,
        ctx: &mut ExternalCtx,
        service: Option<String>,
    ) -> pingora::Result<bool> {
        let tables = &*self.tables;
        let verified = self
            .signing
            .verify_platform(&tables.platform, session.req_header())
            .await;
        if let Err(refusal) = verified {
            self.refuse(session, ctx, rejection::UNAUTHENTICATED);
            ctx.refusal = Some(refusal);
            forward::respond_error(
                session,
                ctx.edge.as_ref(),
                401,
                "unauthenticated",
                PLATFORM_REFUSED,
                |_, _| Ok(()),
            )
            .await?;
            return Ok(true);
        }

        let Some(service) = service.filter(|s| !s.is_empty()) else {
            self.refuse(session, ctx, rejection::INVALID_REQUEST);
            ctx.refusal = Some(
                "a request from the platform names no service in x-encore-service, or one that \
                 is empty or not ascii"
                    .to_string(),
            );
            forward::respond_error(
                session,
                ctx.edge.as_ref(),
                400,
                "invalid_argument",
                "a request from the platform names its service in x-encore-service",
                |_, _| Ok(()),
            )
            .await?;
            return Ok(true);
        };
        if tables.local.contains(&service) {
            self.start_platform(session, ctx, &service);
            ctx.kind = Some(Kind::Platform { service });
            return Ok(false);
        }
        if !tables.services.contains_key(&service) {
            self.refuse(session, ctx, rejection::INVALID_REQUEST);
            ctx.refusal = Some(format!(
                "a request from the platform names service {service:?}, which the app does not \
                 have"
            ));
            forward::respond_error(
                session,
                ctx.edge.as_ref(),
                404,
                "not_found",
                "the app has no such service",
                |_, _| Ok(()),
            )
            .await?;
            return Ok(true);
        }
        // One relayed here for a service elsewhere means the containers'
        // configs disagree: relaying it on could send it back.
        if session.req_header().headers.contains_key(RELAYED_HEADER) {
            tracing::error!(
                service = %service,
                "a request from the platform another container relayed is for a service this \
                 container does not run; the containers' service discovery disagrees"
            );
            self.refuse(session, ctx, rejection::MISDIRECTED);
            ctx.kind = Some(Kind::Platform { service });
            ctx.refusal = Some("this container does not run the service".to_string());
            forward::respond_error(
                session,
                ctx.edge.as_ref(),
                421,
                "unavailable",
                "the called service does not run in this container",
                |_, _| Ok(()),
            )
            .await?;
            return Ok(true);
        }
        let request = session.req_header();
        let force = request
            .headers
            .get(platform::FORCE_TRACE_SAMPLE_HEADER)
            .is_some_and(|value| value.as_bytes() == b"true");
        ctx.edge = Some(self.edge.start_service_relay(
            request,
            &service,
            ctx.client_ip,
            ctx.received.unwrap_or_else(SystemTime::now),
            force,
        ));
        ctx.kind = Some(Kind::Platform { service });
        Ok(false)
    }

    /// Refuses a public request another container's gateway relayed here for
    /// a gateway that does not run here: the containers' service discovery
    /// disagrees, and relaying it on could send it back.
    async fn misdirected_relay(
        &self,
        session: &mut Session,
        ctx: &mut ExternalCtx,
    ) -> pingora::Result<bool> {
        tracing::error!(
            "a public request another container relayed is for a gateway this container does \
             not serve; the containers' service discovery disagrees"
        );
        self.reject(session, ctx, rejection::MISDIRECTED);
        ctx.refusal = Some("this container does not serve the gateway".to_string());
        forward::respond_error(
            session,
            ctx.edge.as_ref(),
            421,
            "unavailable",
            "the gateway does not run in this container",
            |_, _| Ok(()),
        )
        .await?;
        Ok(true)
    }

    /// Starts the edge span of a request the gateway rejects as `error_type`.
    fn reject(&self, session: &Session, ctx: &mut ExternalCtx, error_type: &'static str) {
        self.start_edge(session, ctx, None, Capture::Exchange);
        if let Some(edge) = ctx.edge.as_mut() {
            edge.reject(error_type);
        }
    }
}

/// What kind of request this is, once `request_filter` has looked at it, and
/// the service it is for. One value, so a call or a push always carries its
/// service, and a public request has one exactly when a route matched.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    /// From the public, through the gateway at index `gateway`. `service` is
    /// what its route table said: none when no route matched, and the request
    /// was answered here.
    Public {
        gateway: usize,
        service: Option<String>,
    },
    /// From another container, addressed to `service`. Forwarded only when
    /// it is the app's, verified, or not, under `noop` where the public does
    /// not reach this container, and for a service that runs here.
    Internal { service: String },
    /// From the platform, verified, addressed to `service`: served here when
    /// it runs here, else relayed as it came, with no span here. One another
    /// gateway relayed for a service elsewhere is refused, with a span.
    Platform { service: String },
    /// A Pub/Sub push, for its subscription's service.
    Push { service: String },
    /// From the public, through the gateway at index `gateway`, which its
    /// program serves: passed to the program at `socket` as it came.
    Fronted { gateway: usize, socket: PathBuf },
    /// From the public, for the gateway another container serves, at index
    /// `gateway` among the remote ones: relayed there as it came.
    Relayed { gateway: usize },
}

impl Kind {
    /// The service the request is for, when it has one.
    fn service(&self) -> Option<&str> {
        match self {
            Kind::Public { service, .. } => service.as_deref(),
            Kind::Internal { service } | Kind::Platform { service } | Kind::Push { service } => {
                Some(service)
            }
            Kind::Fronted { .. } | Kind::Relayed { .. } => None,
        }
    }

    /// How the request log names it.
    fn name(&self) -> &'static str {
        match self {
            Kind::Public { .. } => "public",
            Kind::Internal { .. } => "internal",
            Kind::Platform { .. } => "platform",
            Kind::Push { .. } => "push",
            Kind::Fronted { .. } => "fronted",
            Kind::Relayed { .. } => "relayed",
        }
    }
}

#[derive(Default)]
pub(super) struct ExternalCtx {
    kind: Option<Kind>,
    forward: Option<Forward>,
    /// Where on its service a public request goes, when its route rewrites
    /// it.
    service_path: Option<String>,
    method: String,
    path: String,
    /// The host the request is for, which picks the gateway of a public one.
    host: Option<String>,
    /// The address of the client that sent it ([`External::client_ip`]).
    client_ip: Option<IpAddr>,
    /// Whether another container's gateway relayed it here, verified.
    relayed_in: bool,
    correlation_id: Option<String>,
    /// Why a call from another container, or a request from the platform,
    /// was refused, for the request log.
    refusal: Option<String>,
    start: Option<Instant>,
    /// When the request arrived, which its span starts at.
    received: Option<SystemTime>,
    /// The edge span of a public request or one from the platform, or the
    /// span of a call.
    edge: Option<EdgeSpan>,
    /// A public request's Middleware.
    middleware: Hosted,
    /// The request's place in [`External::in_flight`], given up when the
    /// context is dropped, after the request is logged.
    _in_flight: Option<TaskTrackerToken>,
}

impl ExternalCtx {
    /// The gateway a public request came through. None for any other request,
    /// and for one pingora fails before `request_filter` has run.
    fn hosted_gateway<'t>(&self, tables: &'t Tables) -> Option<&'t HostedGateway> {
        match &self.kind {
            Some(Kind::Public { gateway, .. }) => tables.gateways.get(*gateway),
            _ => None,
        }
    }

    /// The CORS policy that applies: the gateway's, for a public request.
    fn cors<'t>(&self, tables: &'t Tables) -> Option<&'t crate::CorsHeadersConfig> {
        self.hosted_gateway(tables).map(|g| &g.cors)
    }

    /// The gateway a public request came through, whoever serves it.
    fn gateway<'t>(&self, tables: &'t Tables) -> Option<&'t str> {
        match &self.kind {
            Some(Kind::Public { gateway, .. } | Kind::Fronted { gateway, .. }) => {
                tables.gateways.get(*gateway).map(|g| g.name.as_str())
            }
            Some(Kind::Relayed { gateway }) => tables
                .remote_gateways
                .get(*gateway)
                .map(|g| g.name.as_str()),
            _ => None,
        }
    }

    /// Whether the request is passed to a gateway program.
    fn fronted(&self) -> bool {
        matches!(self.kind, Some(Kind::Fronted { .. }))
    }

    /// The service this request addresses.
    fn service(&self) -> Option<&str> {
        self.kind.as_ref().and_then(Kind::service)
    }

    /// The request's span's context, for the log lines about it.
    fn log_context(&self) -> Option<Context> {
        self.edge.as_ref().map(EdgeSpan::context)
    }
}

#[async_trait]
impl ProxyHttp for External {
    type CTX = ExternalCtx;

    fn new_ctx(&self) -> Self::CTX {
        ExternalCtx {
            _in_flight: Some(self.in_flight.token()),
            ..ExternalCtx::default()
        }
    }

    fn init_downstream_modules(&self, modules: &mut pingora::modules::http::HttpModules) {
        grpc_web::modules(modules);
    }

    /// A gRPC-Web call is bridged at the gateway the browser reaches,
    /// whichever gateway routes it, before this one knows (ADR 0011).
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
        let tables = &*self.tables;
        crate::normalize_method(session.req_header_mut());
        {
            let req = session.req_header();
            ctx.start = Some(Instant::now());
            ctx.received = Some(SystemTime::now());
            ctx.method = req.method.as_str().to_string();
            ctx.path = req.uri.path().to_string();
            ctx.host = forward::forwarded_host_of(req).or_else(|| host_of(req));
            ctx.correlation_id = req
                .headers
                .get(CORRELATION_ID_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.chars().take(CORRELATION_ID_MAX).collect());
        }
        ctx.client_ip = self.client_ip(session);

        // Behind the front, a request is the public's, for this program's
        // one gateway, which the front picked by its host: healthz, pushes
        // and calls from other containers are the front's.
        if self.behind_front {
            let index = (!tables.gateways.is_empty()).then_some(0);
            return self.public(session, ctx, index).await;
        }

        if ctx.path == HEALTHZ_PATH {
            let draining = self.draining.load(Ordering::SeqCst);
            let (status, body) = health::check(
                &self.identity,
                tables,
                &self.workers,
                self.egress.as_ref(),
                draining,
            )
            .await;
            forward::respond_with(session, None, status, "application/json", &body, |_, _| {
                Ok(())
            })
            .await?;
            return Ok(true);
        }

        if let Some(rid) = ctx.path.strip_prefix(encore_pubsub_push::PUSH_PREFIX) {
            let Some(sub) = tables.push.get(rid) else {
                forward::respond_error(
                    session,
                    ctx.edge.as_ref(),
                    404,
                    "not_found",
                    "no push subscription with this id",
                    |_, _| Ok(()),
                )
                .await?;
                return Ok(true);
            };
            ctx.kind = Some(Kind::Push {
                service: sub.service.clone(),
            });
            // One for a process in another container is relayed to its
            // service's, and taken by its gateway.
            if !push::here(tables, sub) {
                return Ok(false);
            }
            let tracer = self.edge.runtime_tracer();
            match push::take_with_tracer(&self.push, session, tables, rid, sub, Some(&tracer)).await
            {
                Answer::Acked => {
                    let mut resp = ResponseHeader::build(204, None)?;
                    resp.insert_header(header::CONTENT_LENGTH, 0)?;
                    crate::close_if_body_unread(session);
                    session.write_response_header(Box::new(resp), true).await?;
                }
                Answer::Refused {
                    status,
                    code,
                    message,
                    why,
                } => {
                    ctx.refusal = Some(why);
                    forward::respond_error(
                        session,
                        ctx.edge.as_ref(),
                        status,
                        code,
                        message,
                        |_, _| Ok(()),
                    )
                    .await?;
                }
            }
            return Ok(true);
        }

        let addressed = session
            .req_header()
            .headers
            .get(SERVICE_HEADER)
            .map(|v| v.to_str().map(|s| s.trim().to_string()));
        if session
            .req_header()
            .headers
            .contains_key(platform::AUTH_HEADER)
        {
            return self
                .platform(session, ctx, addressed.and_then(Result::ok))
                .await;
        }
        if let Some(addressed) = addressed {
            let service = match addressed {
                Ok(service) if !service.is_empty() => service,
                _ => {
                    self.refuse(session, ctx, rejection::INVALID_REQUEST);
                    forward::respond_error(
                        session,
                        ctx.edge.as_ref(),
                        400,
                        "invalid_argument",
                        "x-encore-service is empty or not ascii",
                        |_, _| Ok(()),
                    )
                    .await?;
                    return Ok(true);
                }
            };
            let verdict = self
                .signing
                .verify(&tables.inbound, session.req_header())
                .await;
            // Whether the call is the app's: unsigned, under `noop`, it is
            // the app's only where the public does not reach this container,
            // whose network then vouches for the caller (ADR 0007).
            let from_the_app = match verdict {
                Ok(Verdict::Verified) => true,
                Ok(Verdict::Unsigned) => !tables.takes_public_requests,
                Err(refusal) => {
                    self.refuse(session, ctx, rejection::UNAUTHENTICATED);
                    ctx.refusal = Some(refusal);
                    ctx.kind = Some(Kind::Internal { service });
                    forward::respond_error(
                        session,
                        ctx.edge.as_ref(),
                        401,
                        "unauthenticated",
                        REFUSED,
                        |_, _| Ok(()),
                    )
                    .await?;
                    return Ok(true);
                }
            };
            match from_the_app {
                true if tables.local.contains(&service) => {
                    self.start_call(session, ctx, &service);
                    if let Some(span) = &mut ctx.edge {
                        span.name_hop(
                            format!("ingress for {service}"),
                            format!("forward to {service}"),
                        );
                    }
                    ctx.kind = Some(Kind::Internal { service });
                    return Ok(false);
                }
                // A caller's gateway sends a call to the container service
                // discovery says runs the service, so the call is not relayed:
                // one for a service that runs elsewhere means the containers'
                // configs disagree.
                true => {
                    tracing::error!(
                        service = %service,
                        "a call from another container is for a service this container does \
                         not run; the caller's service discovery sends it to the wrong container"
                    );
                    self.start_call(session, ctx, &service);
                    if let Some(span) = ctx.edge.as_mut() {
                        span.reject(rejection::MISDIRECTED);
                    }
                    ctx.refusal = Some("this container does not run the service".to_string());
                    ctx.kind = Some(Kind::Internal { service });
                    forward::respond_error(
                        session,
                        ctx.edge.as_ref(),
                        421,
                        "unavailable",
                        "the called service does not run in this container",
                        |_, _| Ok(()),
                    )
                    .await?;
                    return Ok(true);
                }
                // Nothing vouches for the caller, so this is a public
                // request, whatever service it names. If a gateway relayed it
                // here, that gateway set `Host` to this container, and the
                // host it was sent to in `x-forwarded-host`.
                false => {
                    if let Some(host) = forward::forwarded_host_of(session.req_header()) {
                        ctx.host = Some(host);
                    }
                }
            }
        }

        // A public request another container's gateway relayed here, for a
        // gateway this one hosts. Verified, it is served as the client's;
        // unsigned, as any public request, but it is not relayed again.
        let mut relayed_here = false;
        if let Some(named) = session.req_header().headers.get(GATEWAY_HEADER) {
            let named = named.to_str().map(|s| s.trim().to_string());
            let verdict = self
                .signing
                .verify(&tables.inbound, session.req_header())
                .await;
            match verdict {
                Ok(Verdict::Verified) => {
                    let hosted = named
                        .ok()
                        .and_then(|named| tables.gateways.iter().position(|g| g.name == named));
                    let Some(index) = hosted else {
                        return self.misdirected_relay(session, ctx).await;
                    };
                    // Its signature covers its ID, so a copy of it is the
                    // same relay, and is served once.
                    let id = session
                        .req_header()
                        .headers
                        .get(RELAY_ID_HEADER)
                        .and_then(|v| v.to_str().ok());
                    if !id.is_some_and(|id| self.relay_ids.first(id, Instant::now())) {
                        self.refuse(session, ctx, rejection::UNAUTHENTICATED);
                        ctx.refusal = Some(match id {
                            Some(_) => "a relay already served".to_string(),
                            None => "a relay without an ID".to_string(),
                        });
                        forward::respond_error(
                            session,
                            ctx.edge.as_ref(),
                            401,
                            "unauthenticated",
                            REFUSED,
                            |_, _| Ok(()),
                        )
                        .await?;
                        return Ok(true);
                    }
                    ctx.relayed_in = true;
                    ctx.client_ip = relayed_client_ip(session.req_header()).or(ctx.client_ip);
                    return self.public(session, ctx, Some(index)).await;
                }
                Ok(Verdict::Unsigned) => relayed_here = true,
                Err(refusal) => {
                    self.refuse(session, ctx, rejection::UNAUTHENTICATED);
                    ctx.refusal = Some(refusal);
                    forward::respond_error(
                        session,
                        ctx.edge.as_ref(),
                        401,
                        "unauthenticated",
                        REFUSED,
                        |_, _| Ok(()),
                    )
                    .await?;
                    return Ok(true);
                }
            }
        }

        // A public request: its host picks the gateway, or failing that the
        // container's own.
        let picked = tables.pick(ctx.host.as_deref()).or_else(|| {
            let own = host_of(session.req_header())?;
            let picked = tables.pick(Some(&own))?;
            ctx.host = Some(own);
            Some(picked)
        });
        match picked {
            Some(Picked::Hosted(index)) => self.public(session, ctx, Some(index)).await,
            Some(Picked::Remote(_)) if relayed_here => self.misdirected_relay(session, ctx).await,
            Some(Picked::Remote(gateway)) => {
                ctx.kind = Some(Kind::Relayed { gateway });
                Ok(false)
            }
            None => self.public(session, ctx, None).await,
        }
    }

    async fn upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Box<HttpPeer>> {
        // A gRPC-Web call, bridged here before it was routed, goes on as
        // gRPC wherever it goes, over HTTP/2 (ADR 0011).
        let http2 = session.is_http2() || grpc_web::bridged(session);
        if let Some(Kind::Fronted { socket, .. }) = &ctx.kind {
            return program_peer(socket, http2);
        }
        if let Some(Kind::Relayed { gateway }) = &ctx.kind {
            let tables = &*self.tables;
            let remote = &tables.remote_gateways[*gateway];
            let path = forward::path_and_query(session.req_header());
            let forward = Forward::relay(
                tables,
                &self.signing,
                remote.name.clone(),
                remote.target.clone(),
                path,
            )?;
            let peer = forward.peer(&tables.lookups, http2).await?;
            ctx.forward = Some(forward);
            return Ok(peer);
        }
        let Some(service) = ctx.service() else {
            return Err(forward::out_of_order(
                "request_filter let a request through without a service",
            ));
        };
        let service = service.to_string();
        let tables = &*self.tables;
        let Some(target) = tables.services.get(&service).cloned() else {
            edge::in_context(ctx.log_context(), || {
                tracing::error!(
                    service = %service,
                    "a request was routed to a service this container has no address for; \
                     the deployment's service discovery is missing it"
                )
            });
            ctx.middleware.rejected_by_gateway();
            return Err(pingora::Error::explain(
                ErrorType::HTTPStatus(404),
                "unknown service",
            ));
        };
        // At the path its route sends it to, when it rewrites, the query
        // kept: the forward sets the path the hop is sent.
        let path = match &ctx.service_path {
            Some(rewritten) => match session.req_header().uri.query() {
                Some(query) => format!("{rewritten}?{query}"),
                None => rewritten.clone(),
            },
            None => forward::path_and_query(session.req_header()),
        };
        let forward = Forward::new(tables, &self.signing, service, target, path)?;
        if let Some(span) = ctx.edge.as_mut() {
            forward.start_upstream(span, session.req_header().method.as_str());
        }
        let peer = forward.peer(&tables.lookups, http2).await?;
        ctx.middleware.upstream_started();
        ctx.forward = Some(forward);
        Ok(peer)
    }

    fn fail_to_connect(
        &self,
        _session: &mut Session,
        _peer: &HttpPeer,
        ctx: &mut Self::CTX,
        e: Box<pingora::Error>,
    ) -> Box<pingora::Error> {
        if ctx.fronted() {
            // Starting, restarting or gone: the client is told so, and
            // why is for the log. Not retried: a program that refused this
            // connection refuses the next.
            ctx.refusal = Some(format!("connecting to the gateway program: {e}"));
            return pingora::Error::explain(ErrorType::HTTPStatus(503), PROGRAM_UNAVAILABLE);
        }
        if let Some(span) = ctx.edge.as_mut() {
            span.end_upstream(Some(&e));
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
        if let Some(span) = ctx.edge.as_mut() {
            span.end_upstream(Some(&e));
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
        if let Some(span) = ctx.edge.as_mut() {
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
    ) -> pingora::Result<Option<Duration>> {
        if let (true, Some(span)) = (end_of_stream, ctx.edge.as_mut()) {
            span.end_upstream(None);
        }
        if end_of_stream {
            ctx.middleware.upstream_ended();
        }
        Ok(None)
    }

    async fn upstream_request_filter(
        &self,
        session: &mut Session,
        upstream: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()>
    where
        Self::CTX: Send + Sync,
    {
        grpc_web::upstream_request(session, upstream)?;
        // The front's to set, for a gateway program, and a relaying
        // gateway's, and no one else's. No gateway sets `x-encore-frontend`
        // any more, but those before ADR 0008 acted on it, so a client's
        // goes no further.
        upstream.remove_header(CLIENT_IP_HEADER);
        upstream.remove_header(GATEWAY_HEADER);
        upstream.remove_header(FRONTEND_HEADER);
        upstream.remove_header(RELAY_ID_HEADER);
        // Never Encore's, whatever the request: Encore sends no header
        // spelled so, and a WSGI app would read it as one it does.
        crate::strip_underscored(upstream);
        // A request from the platform for a service elsewhere goes as it came,
        // for that container's gateway to verify and record.
        let relayed = matches!(ctx.kind, Some(Kind::Platform { .. }))
            && ctx.forward.as_ref().is_some_and(|f| !f.target.local);
        if relayed {
            upstream.insert_header(RELAYED_HEADER, "1")?;
        } else {
            // Verified here, and of no use past this hop.
            upstream.remove_header(platform::AUTH_HEADER);
            upstream.remove_header(RELAYED_HEADER);
        }
        if ctx.fronted() {
            // As it came, but for who sent it, which the program cannot see:
            // the peer, or for a request another container's gateway relayed,
            // the client that gateway names.
            if let Some(client) = ctx.client_ip {
                upstream.insert_header(CLIENT_IP_HEADER, client.to_string())?;
            }
            // A relayed one came addressed to this container: it goes to the
            // program for the host it was first sent to, as it would have,
            // had that host's gateway run where it arrived.
            if ctx.relayed_in
                && let Some(host) = &ctx.host
            {
                upstream.insert_header(header::HOST, host.as_str())?;
            }
            return Ok(());
        }
        match ctx.kind {
            Some(Kind::Platform { .. }) if relayed => {}
            Some(Kind::Platform { .. }) => {
                crate::strip_meta(upstream);
                auth::mark_platform(upstream)?;
            }
            Some(Kind::Public { .. }) => {
                // Services trust call metadata from the gateway, never from the
                // public. The Request Context the gateway's Middleware set
                // is the gateway's, and goes in its place, before the request
                // is marked and signed.
                crate::strip_meta(upstream);
                crate::strip_cron(upstream);
                ctx.middleware.write_context(upstream)?;
                if let Some(host) = &ctx.host {
                    upstream.insert_header("x-forwarded-host", host.as_str())?;
                }
                if upstream.headers.get("x-forwarded-proto").is_none() {
                    upstream.insert_header("x-forwarded-proto", "http")?;
                }
                if let Some(client) = ctx.client_ip {
                    let forwarded_for = match upstream.headers.get("x-forwarded-for") {
                        Some(prior) => {
                            format!("{}, {client}", String::from_utf8_lossy(prior.as_bytes()))
                        }
                        None => client.to_string(),
                    };
                    upstream.insert_header("x-forwarded-for", forwarded_for)?;
                }
            }
            // As it came, for its gateway to serve, but for call metadata,
            // which its signature would otherwise vouch for, and with what
            // that gateway cannot see: the host it was sent to and who sent
            // it.
            //
            // Its signature covers both, and an ID that is this relay's alone,
            // so a captured copy is served neither as another client's, nor
            // for another host, nor twice.
            Some(Kind::Relayed { .. }) => {
                crate::strip_meta(upstream);
                crate::strip_cron(upstream);
                if let Some(host) = &ctx.host {
                    upstream.insert_header("x-forwarded-host", host.as_str())?;
                }
                if let Some(client) = ctx.client_ip {
                    upstream.insert_header(CLIENT_IP_HEADER, client.to_string())?;
                }
                upstream.insert_header(RELAY_ID_HEADER, self.relay_ids.next())?;
            }
            // A push comes from the provider, not a service, so it may not
            // claim to be a caller, or a cron job's run, either.
            Some(Kind::Push { .. }) => {
                crate::strip_meta(upstream);
                crate::strip_cron(upstream);
            }
            // The platform is named as the caller only by the gateway that
            // verified its signature, for a service it runs. Only its
            // signature vouches for a cron job's run, too, and a call's is
            // the calling container's: a run reaches a service as a request
            // from the platform, here or relayed with that signature, never
            // as a call.
            Some(Kind::Internal { .. }) => {
                auth::strip_platform_caller(upstream);
                crate::strip_cron(upstream);
            }
            Some(Kind::Fronted { .. }) | None => {}
        }
        // An upstream attempt parents the next hop. A public gateway relay
        // keeps the client's context so the serving gateway can sample it.
        if let Some(span) = &ctx.edge {
            span.inject(upstream)?;
        }
        let Some(forward) = &ctx.forward else {
            return Err(forward::out_of_order(
                "the request reached upstream_request_filter before upstream_peer chose its target",
            ));
        };
        forward.rewrite(upstream)?;
        if forward.target.local {
            self.edge.mark(upstream)?;
        }
        match (&forward.signer, &ctx.kind) {
            // Relayed as it came: that container's gateway verifies the
            // platform's signature.
            (Some(_), Some(Kind::Platform { .. })) => Ok(()),
            // A push needs no signature, and the signing service signs only
            // the requests a gateway's routes forward: the container it is
            // relayed to takes it by its path, and verifies its token.
            (Some(Signer::Service(_)), Some(Kind::Push { .. })) => Ok(()),
            // For another container: its gateway verifies this signature.
            (Some(signer), _) => signer.sign(&forward.service, upstream).await,
            // A call that is the app's, or a request from the platform, for a
            // service here.
            (None, Some(Kind::Internal { .. } | Kind::Platform { .. })) => {
                auth::mark_for_service(upstream)
            }
            (None, _) => Ok(()),
        }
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
        if let Some(cors) = ctx.cors(&self.tables) {
            cors.apply(session.req_header(), upstream_response, ctx.edge.as_ref())?;
        }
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

    async fn logging(&self, session: &mut Session, e: Option<&pingora::Error>, ctx: &mut Self::CTX)
    where
        Self::CTX: Send + Sync,
    {
        let Some(start) = ctx.start else { return };
        // Healthz is polled constantly, and is not a request anyone traces.
        if ctx.path == HEALTHZ_PATH {
            return;
        }
        // The program logs what it serves; the front, what it could not
        // pass on.
        if ctx.fronted() && e.is_none() && ctx.refusal.is_none() {
            return;
        }
        let status = session
            .response_written()
            .map_or(0, |resp| resp.status.as_u16());
        let kind = ctx.kind.as_ref().map_or("unrouted", Kind::name);
        let error = e
            .map(|e| e.to_string().trim().to_string())
            .or_else(|| ctx.refusal.clone());
        edge::in_context(ctx.log_context(), || {
            crate::log_request(crate::RequestLog {
                listener: "external",
                kind,
                gateway: ctx.gateway(&self.tables),
                method: &ctx.method,
                path: &ctx.path,
                service: ctx.service(),
                status,
                duration_ms: start.elapsed().as_millis() as u64,
                correlation_id: ctx.correlation_id.as_deref(),
                error: error.as_deref(),
            })
        });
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
        let status = forward::error_status(e);
        let (code, message) = forward::error_reply(status, e);
        let log_context = ctx.log_context();
        let written = async {
            let (mut resp, body) = forward::error_response(status, code, message)?;
            // The request's Middleware sees the gateway's error as it would
            // a service's: its response headers, and the body it meters.
            ctx.middleware.response(&mut resp, ctx.edge.as_ref()).await;
            // A trace that cannot be named costs the client nothing: the
            // error is answered all the same.
            if let Some(Err(e)) = ctx.edge.as_ref().map(|edge| edge.name_trace(&mut resp)) {
                edge::in_context(log_context.clone(), || {
                    tracing::error!("failed naming the trace on error response: {e}")
                });
            }
            // Error responses need CORS too, or the browser reports an opaque
            // CORS failure instead of the status. Last, as on every answer.
            if let Some(Err(e)) = ctx
                .cors(&self.tables)
                .map(|cors| cors.apply(session.req_header(), &mut resp, ctx.edge.as_ref()))
            {
                edge::in_context(log_context.clone(), || {
                    tracing::error!("failed setting cors headers on error response: {e}")
                });
            }
            ctx.middleware.response_body(&Some(body.clone()), true);
            forward::write_response(session, resp, body).await
        }
        .await;
        if let Err(e) = written {
            edge::in_context(log_context, || {
                tracing::error!("failed to send error response to downstream: {e}")
            });
        }
        FailToProxy {
            error_code: status,
            can_reuse_downstream: false,
        }
    }
}

/// The peer a request for a gateway program is passed to: its socket, in the
/// client's protocol, so a gRPC call stays HTTP/2 end to end.
#[cfg(unix)]
fn program_peer(socket: &Path, http2: bool) -> pingora::Result<Box<HttpPeer>> {
    let path = socket.to_str().ok_or_else(|| {
        pingora::Error::explain(
            ErrorType::InternalError,
            "the gateway program's socket path is not UTF-8",
        )
    })?;
    let mut peer = HttpPeer::new_uds(path, false, String::new())?;
    peer.options.connection_timeout = Some(PROGRAM_CONNECT_TIMEOUT);
    if http2 {
        peer.options.alpn = pingora::protocols::ALPN::H2;
    }
    Ok(Box::new(peer))
}

// Pingora's upstream UDS connector is Unix-only. Gateway programs in
// containers use it; local Windows runs communicate over TCP instead.
#[cfg(not(unix))]
fn program_peer(_socket: &Path, _http2: bool) -> pingora::Result<Box<HttpPeer>> {
    Err(pingora::Error::explain(
        ErrorType::InternalError,
        "forwarding to a container gateway program requires Unix",
    ))
}

/// The host a request is for: `Host`, or HTTP/2's `:authority`.
fn host_of(req: &RequestHeader) -> Option<String> {
    req.headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .map(str::to_string)
        .or_else(|| req.uri.authority().map(|a| a.to_string()))
}

/// The client a public request another container's gateway relayed came
/// from, as that gateway names it, in [`CLIENT_IP_HEADER`]. Trusted only on a
/// request whose signature verified.
fn relayed_client_ip(req: &RequestHeader) -> Option<IpAddr> {
    req.headers
        .get(CLIENT_IP_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
}
