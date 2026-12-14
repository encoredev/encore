//! The egress endpoint: where this container's services send their calls to
//! other services.
//!
//! A call to a service in this container has its span here, where it reaches
//! its target, with a client span for each attempt to send it
//! ([`crate::edge`]). A call to another container has its spans at that
//! container's external listener, and its `traceparent` goes along unchanged.
//! The response to a call with its span here names its trace in
//! [`edge::TRACE_ID_HEADER`].
//!
//! With the propagation check on, every call is judged by the mark of the
//! request it was made for, and reported if it lost its context
//! ([`EdgeTracer::check_call`]); one to a service here is marked anew as the
//! request that service is handed. A call to another container is marked by
//! its external listener.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use async_trait::async_trait;
use bytes::Bytes;
use encore_reqauth::platform;
use encore_runtime_proxy::SERVICE_HEADER;
use pingora::ErrorType;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::{FailToProxy, ProxyHttp, Session};
use pingora::upstreams::peer::HttpPeer;
use tokio_util::task::task_tracker::{TaskTracker, TaskTrackerToken};

use super::auth;
use super::forward::{self, Forward};
use super::tables::Tables;
use crate::edge::{self, EdgeSpan, EdgeTracer};

pub(super) struct Egress {
    pub tables: Arc<Tables>,
    /// Holds every request until it has been logged, so stopping can wait
    /// for the requests in flight.
    pub in_flight: TaskTracker,
    pub edge: EdgeTracer,
}

#[derive(Default)]
pub(super) struct EgressCtx {
    forward: Option<Forward>,
    method: String,
    path: String,
    service: Option<String>,
    start: Option<Instant>,
    /// The span of a call to a service in this container.
    span: Option<EdgeSpan>,
    /// The request's place in [`Egress::in_flight`], given up when the
    /// context is dropped, after the request is logged.
    _in_flight: Option<TaskTrackerToken>,
}

#[async_trait]
impl ProxyHttp for Egress {
    type CTX = EgressCtx;

    fn new_ctx(&self) -> Self::CTX {
        EgressCtx {
            _in_flight: Some(self.in_flight.token()),
            ..EgressCtx::default()
        }
    }

    async fn upstream_peer(
        &self,
        session: &mut Session,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<Box<HttpPeer>> {
        ctx.start = Some(Instant::now());
        let received = SystemTime::now();
        let (service, path) = {
            let req = session.req_header();
            ctx.method = req.method.as_str().to_string();
            ctx.path = req.uri.path().to_string();
            let query = req.uri.query();
            // The service is named by `x-encore-service`, with the path left
            // alone, or by the first path segment, which is stripped — the
            // same rule as the local run's proxy.
            let (service, rest) =
                encore_runtime_proxy::route(req.headers.get(SERVICE_HEADER), req.uri.path())
                    .map_err(|err| {
                        pingora::Error::explain(ErrorType::HTTPStatus(err.status()), err.message())
                    })?;
            let path = match query {
                Some(query) => format!("{rest}?{query}"),
                None => rest.to_string(),
            };
            (service.to_string(), path)
        };
        let routed = path.split_once('?').map_or(path.as_str(), |(p, _)| p);
        ctx.service = Some(service.clone());

        let tables = &*self.tables;
        let Some(target) = tables.services.get(&service).cloned() else {
            tracing::error!(
                service = %service,
                "a service called another this container has no address for; \
                 the deployment's service discovery is missing it"
            );
            return Err(pingora::Error::explain(
                ErrorType::HTTPStatus(404),
                "unknown service",
            ));
        };
        {
            let client = session
                .client_addr()
                .and_then(|a| a.as_inet())
                .map(|a| a.ip());
            let (mut span, action) = if target.local {
                (
                    self.edge
                        .start_call(session.req_header(), &service, routed, client, received),
                    "forward",
                )
            } else {
                (
                    self.edge.start_service_relay(
                        session.req_header(),
                        &service,
                        client,
                        received,
                        false,
                    ),
                    "relay",
                )
            };
            span.name_hop(
                format!("egress to {service}"),
                format!("{action} to {service}"),
            );
            ctx.span = Some(span);
        }
        self.edge
            .check_call(session.req_header(), &service, routed, ctx.span.as_mut());
        // Egress is the edge's alone, which holds the keys: a gateway
        // program's code calls through the edge's too.
        let forward = Forward::new(tables, &auth::Signing::Keys, service, target, path)?;
        if let Some(span) = ctx.span.as_mut() {
            forward.start_upstream(span, session.req_header().method.as_str());
        }
        let peer = forward.peer(&tables.lookups, session.is_http2()).await?;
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
        let e = edge::proxy_error(peer, session, e, client_reused);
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
        if let Some(span) = ctx.span.as_mut() {
            span.upstream_response(upstream_response);
        }
        Ok(())
    }

    async fn response_filter(
        &self,
        _session: &mut Session,
        upstream_response: &mut ResponseHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()>
    where
        Self::CTX: Send + Sync,
    {
        if let Some(span) = &ctx.span {
            span.name_trace(upstream_response)?;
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
        if let (true, Some(span)) = (end_of_stream, ctx.span.as_mut()) {
            span.end_upstream(None);
        }
        Ok(None)
    }

    async fn upstream_request_filter(
        &self,
        _session: &mut Session,
        upstream: &mut RequestHeader,
        ctx: &mut Self::CTX,
    ) -> pingora::Result<()>
    where
        Self::CTX: Send + Sync,
    {
        // The call metadata is the calling service's, and goes along as it is:
        // to a service here unchanged, and to another container signed. Only
        // the platform signs `x-encore-auth`, and only a gateway that verified
        // it names the platform as the caller: a service can do neither. Nor
        // is a service's call ever a cron job's run, which only the
        // platform's signature vouches for. A service here served through
        // WSGI would read a header spelled with `_` as either, so none goes
        // along.
        upstream.remove_header(platform::AUTH_HEADER);
        auth::strip_platform_caller(upstream);
        crate::strip_cron(upstream);
        crate::strip_underscored(upstream);
        let Some(forward) = &ctx.forward else {
            return Err(forward::out_of_order(
                "the request reached upstream_request_filter before upstream_peer chose its target",
            ));
        };
        forward.rewrite(upstream)?;
        if let Some(span) = &ctx.span {
            span.inject(upstream)?;
        }
        if forward.target.local {
            self.edge.mark(upstream)?;
        }
        match &forward.signer {
            Some(signer) => signer.sign(&forward.service, upstream).await,
            None => Ok(()),
        }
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
    ) -> pingora::Result<Option<Duration>>
    where
        Self::CTX: Send + Sync,
    {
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
        if let Some(span) = &mut ctx.span {
            span.response_trailers(trailers);
        }
        Ok(None)
    }

    async fn logging(&self, session: &mut Session, e: Option<&pingora::Error>, ctx: &mut Self::CTX)
    where
        Self::CTX: Send + Sync,
    {
        let Some(start) = ctx.start else { return };
        let status = session
            .response_written()
            .map_or(0, |resp| resp.status.as_u16());
        let error = e.map(|e| e.to_string().trim().to_string());
        let log_context = ctx.span.as_ref().map(EdgeSpan::context);
        edge::in_context(log_context, || {
            crate::log_request(crate::RequestLog {
                listener: "egress",
                kind: "internal",
                gateway: None,
                method: &ctx.method,
                path: &ctx.path,
                service: ctx.service.as_deref(),
                status,
                duration_ms: start.elapsed().as_millis() as u64,
                correlation_id: None,
                error: error.as_deref(),
            })
        });
        if let Some(mut span) = ctx.span.take() {
            span.record_exchange(session.response_written());
            span.end(status, e);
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
        if let Err(e) =
            forward::respond_error(session, ctx.span.as_ref(), status, code, message, |_, _| {
                Ok(())
            })
            .await
        {
            edge::in_context(ctx.span.as_ref().map(EdgeSpan::context), || {
                tracing::error!("failed to send error response to downstream: {e}")
            });
        }
        FailToProxy {
            error_code: status,
            can_reuse_downstream: false,
        }
    }
}
