//! A [`ChainRun`] driven through a gateway's pingora phases: what the local
//! gateway and the container's external listener share, each keeping a
//! [`Hosted`] in its per-request context and calling it from the phase each
//! method names.

use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use encore_reqauth::reqctx;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::proxy::Session;

use super::{Chain, ChainRun, CompleteFacts, RequestFacts, RequestOutcome, TraceContext};
use crate::CorsHeadersConfig;
use crate::edge::{EdgeSpan, FLUSH_BUDGET};
use crate::router::Routed;

/// A request's Middleware, between pingora's phases.
#[derive(Default)]
pub(crate) struct Hosted {
    /// None until a routed request matches a Middleware, and for one that
    /// matches none.
    run: Option<ChainRun>,
    /// The Request Context fields the `request` hooks set, encoded, by name.
    context: Vec<(String, String)>,
    /// When the first attempt to send the request upstream started.
    upstream_started: Option<Instant>,
    /// How long the attempts took, once over.
    upstream_took: Option<Duration>,
    /// Whether the gateway answered the request itself after routing it.
    rejected_by_gateway: bool,
    /// Whether the `response` hooks have run, on a service's response or on
    /// the error the gateway answered with instead: once per request.
    responded: bool,
}

/// What a gateway knows of a routed request, for its Middleware.
pub(crate) struct Arrival<'a> {
    pub gateway: &'a str,
    pub host: Option<&'a str>,
    /// The client's address: the connection's peer, or the one a front
    /// names.
    pub client_ip: Option<std::net::IpAddr>,
    pub received: Option<SystemTime>,
    pub started: Option<Instant>,
}

impl Hosted {
    /// From `request_filter`, once the request is routed as `routed` and its
    /// edge span started: runs the `request` hooks of the Middleware in
    /// `chain` that match it.
    ///
    /// `Ok(true)` when one answered the request: its answer is written, with
    /// `cors` applied as on every answer the gateway writes, after the
    /// `response` hooks of the Middleware before it.
    pub async fn request(
        &mut self,
        chain: &Chain,
        routed: &Routed<'_>,
        session: &mut Session,
        arrival: Arrival<'_>,
        mut edge: Option<&mut EdgeSpan>,
        cors: &CorsHeadersConfig,
    ) -> pingora::Result<bool> {
        if chain.is_empty() {
            return Ok(false);
        }
        let facts = RequestFacts {
            gateway: arrival.gateway,
            host: arrival.host,
            client_ip: arrival.client_ip,
            trace: edge.as_deref().map(|edge| TraceContext {
                traceparent: edge.traceparent(),
                tracestate: edge.tracestate(),
            }),
            received: arrival.received.unwrap_or_else(SystemTime::now),
            started: arrival.started.unwrap_or_else(Instant::now),
        };
        let Some(mut run) = chain.start(routed, session.req_header(), facts) else {
            return Ok(false);
        };
        let outcome = run.run_request(session.req_header_mut()).await;
        if let Some(edge) = edge.as_deref_mut() {
            edge.record_hook_calls(run.take_calls());
        }
        let (rejection, by, failure) = match outcome {
            RequestOutcome::Continue {
                context,
                attributes,
            } => {
                if let Some(edge) = edge {
                    edge.set_attributes(&attributes);
                }
                self.context = context;
                self.run = Some(run);
                return Ok(false);
            }
            RequestOutcome::Respond {
                rejection,
                by,
                failure,
            } => (rejection, by, failure),
        };

        let (mut resp, body) = rejection.response()?;
        run.run_response(&mut resp).await;
        if let Some(edge) = edge.as_deref_mut() {
            edge.reject_by_middleware(&by, failure.as_ref());
            edge.record_hook_calls(run.take_calls());
            edge.name_trace(&mut resp)?;
        }
        cors.apply(session.req_header(), &mut resp, edge.as_deref())?;
        run.response_body(Some(&body), true);
        self.run = Some(run);
        crate::close_if_body_unread(session);
        session.write_response_header(Box::new(resp), false).await?;
        session.write_response_body(Some(body), true).await?;
        Ok(true)
    }

    /// From `upstream_request_filter`, after the client's call metadata is
    /// stripped and before the request is marked and signed: writes the
    /// Request Context fields the Middleware set, so the propagation mark
    /// says the request carries them, and a signature covers them.
    pub fn write_context(&self, upstream: &mut RequestHeader) -> pingora::Result<()> {
        for (name, value) in &self.context {
            upstream.insert_header(reqctx::header_name(name), value.as_str())?;
        }
        Ok(())
    }

    /// From `response_filter`, before CORS, which goes last: runs the
    /// `response` hooks.
    ///
    /// Also from `fail_to_proxy`, on the error response the gateway answers a
    /// routed request with, so Middleware that sets response headers or
    /// meters responses sees the gateway's 502s as it sees a service's 500s.
    /// Hooks that already ran on a response are not run again.
    pub async fn response(&mut self, resp: &mut ResponseHeader, edge: Option<&EdgeSpan>) {
        let Some(run) = &mut self.run else {
            return;
        };
        if std::mem::replace(&mut self.responded, true) {
            return;
        }
        run.run_response(resp).await;
        if let Some(edge) = edge {
            edge.record_hook_calls(run.take_calls());
        }
    }

    /// From `request_body_filter`.
    pub fn request_body(&mut self, body: &Option<Bytes>, end: bool) {
        if let Some(run) = &mut self.run {
            run.request_body(body.as_ref(), end);
        }
    }

    /// From `response_body_filter`.
    pub fn response_body(&mut self, body: &Option<Bytes>, end: bool) {
        if let Some(run) = &mut self.run {
            run.response_body(body.as_ref(), end);
        }
    }

    /// From `upstream_peer`: an attempt to send the request upstream starts.
    pub fn upstream_started(&mut self) {
        self.upstream_started.get_or_insert_with(Instant::now);
    }

    /// When the upstream's response is over, or the attempt failed.
    pub fn upstream_ended(&mut self) {
        if let Some(started) = self.upstream_started {
            self.upstream_took = Some(started.elapsed());
        }
    }

    /// The gateway answers the routed request itself.
    pub fn rejected_by_gateway(&mut self) {
        self.rejected_by_gateway = true;
    }

    /// From `logging`: hands the request, done with `status` (0 when none
    /// was written) and `error`, to the `complete` hooks.
    pub fn complete(&mut self, req: &RequestHeader, status: u16, error: Option<&pingora::Error>) {
        let Some(run) = self.run.take() else {
            return;
        };
        run.complete(
            req,
            CompleteFacts {
                status,
                error: error.map(|e| e.to_string().trim().to_string()),
                rejected_by_gateway: self.rejected_by_gateway,
                upstream_duration: self.upstream_took,
            },
        );
    }
}

/// Calls the `complete` hooks still queued, for a stopping gateway, and says
/// how many were dropped while it served.
pub(crate) async fn finish(chains: Vec<Chain>) {
    for chain in chains {
        if chain.is_empty() {
            continue;
        }
        if !chain.shutdown(FLUSH_BUDGET).await {
            tracing::warn!("stopping before every middleware complete hook was called");
        }
        let dropped = chain.dropped_completions();
        if dropped > 0 {
            tracing::warn!(
                dropped,
                "middleware complete hooks did not keep up; finished requests' events were \
                 dropped"
            );
        }
    }
}
