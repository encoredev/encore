//! What both endpoints do once they know the target service: dial it, and
//! rewrite the request for the hop.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use bytes::Bytes;
use encore_runtime_proxy::SERVICE_HEADER;
use http::Uri;
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::protocols::ALPN;
use pingora::proxy::Session;
use pingora::upstreams::peer::HttpPeer;
use pingora::{ErrorSource, ErrorType, OrErr};
use tokio::sync::OnceCell;

use super::auth::{Signer, Signing};
use super::tables::{ServiceTarget, Tables};
use crate::edge::EdgeSpan;

/// The header naming the gateway a relayed public request is for
/// ([`MetaKey::Gateway`](encore_reqauth::meta::MetaKey::Gateway)), which its
/// signature covers.
pub(super) const GATEWAY_HEADER: &str = "x-encore-gateway";

/// The header gateways before gateway ADR 0008 named the frontend a relayed
/// public request was for in
/// ([`MetaKey::Frontend`](encore_reqauth::meta::MetaKey::Frontend)). No
/// gateway sends it now, and none acts on it, but it is stripped from every
/// hop, so a client's never reaches a service, or a gateway that would.
pub(super) const FRONTEND_HEADER: &str = "x-encore-frontend";

/// How long resolving a target's host, and connecting to it, may each take.
/// Enough for a SYN to be resent twice; a target that does not answer by then
/// is down or unreachable.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a connection may take with its TLS handshake.
const TOTAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

type Lookup = OnceCell<Result<SocketAddr, String>>;

/// Overlapping requests to a configured authority share one OS lookup.
/// The keys come only from service discovery, never request headers.
#[derive(Default)]
pub(super) struct Lookups(Mutex<HashMap<String, Weak<Lookup>>>);

impl Lookups {
    fn pending(&self, authority: &str) -> Arc<Lookup> {
        let mut pending = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lookup) = pending.get(authority).and_then(Weak::upgrade)
            && !lookup.initialized()
        {
            return lookup;
        }
        let lookup = Arc::new(OnceCell::new());
        pending.insert(authority.to_string(), Arc::downgrade(&lookup));
        lookup
    }

    async fn resolve(&self, authority: &str) -> Result<SocketAddr, String> {
        if let Ok(addr) = authority.parse() {
            return Ok(addr);
        }
        let lookup = self.pending(authority);
        // Each caller has its own deadline. If the caller doing the lookup
        // goes away, OnceCell lets a waiter take over.
        let result = lookup.get_or_init(|| async {
            tokio::net::lookup_host(authority)
                .await
                .map_err(|e| e.to_string())?
                .next()
                .ok_or_else(|| "it has no addresses".to_string())
        });
        tokio::time::timeout(CONNECT_TIMEOUT, result)
            .await
            .map_err(|_| format!("timed out after {CONNECT_TIMEOUT:?}"))?
            .clone()
    }
}

/// What a hop is addressed to, which the next container's gateway routes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Addressed {
    /// A service, named in `x-encore-service`.
    Service,
    /// A gateway, named in `x-encore-gateway`: a public request relayed to
    /// the container serving it.
    Gateway,
}

/// Where a request is forwarded, once decided.
#[derive(Debug, Clone)]
pub(super) struct Forward {
    /// The service the request is for, or the gateway for one relayed to
    /// another container's gateway.
    pub service: String,
    pub addressed: Addressed,
    pub target: ServiceTarget,
    /// The path and query the target is sent, before its base path.
    pub path: String,
    /// How the request is signed for the target: by its method or the
    /// signing service when it is in another container, not when it is in
    /// this one.
    pub signer: Option<Signer>,
}

impl Forward {
    /// The forward to `target` for `service`, signed as `signing` signs.
    pub fn new(
        tables: &Tables,
        signing: &Signing,
        service: String,
        target: ServiceTarget,
        path: String,
    ) -> pingora::Result<Forward> {
        let signer = if target.local {
            None
        } else {
            Some(signing.signer(&tables.signers, &service)?)
        };
        Ok(Forward {
            service,
            addressed: Addressed::Service,
            target,
            path,
            signer,
        })
    }

    /// The forward of a public request to `target`, the container serving
    /// `gateway`, signed with the gateway's method from `tables`.
    pub fn relay(
        tables: &Tables,
        signing: &Signing,
        gateway: String,
        target: ServiceTarget,
        path: String,
    ) -> pingora::Result<Forward> {
        let signer = signing.signer(&tables.gateway_signers, &gateway)?;
        Ok(Forward {
            service: gateway,
            addressed: Addressed::Gateway,
            target,
            path,
            signer: Some(signer),
        })
    }
}

impl Forward {
    /// The peer to dial for this hop. The client's protocol is carried
    /// through, so a gRPC call stays HTTP/2 end to end.
    ///
    /// Never reuse a completed lookup: a target that moves must be found
    /// at its new address, even when a previous connection is still open.
    pub async fn peer(&self, lookups: &Lookups, http2: bool) -> pingora::Result<Box<HttpPeer>> {
        let authority = self.target.authority();
        let addr = lookups.resolve(&authority).await.map_err(|why| {
            pingora::Error::explain(
                ErrorType::ConnectNoRoute,
                format!(
                    "could not resolve {authority} for service {}: {why}",
                    self.service
                ),
            )
            .into_up()
        })?;
        let mut peer = HttpPeer::new(addr, self.target.tls, self.target.host.clone());
        peer.options.connection_timeout = Some(CONNECT_TIMEOUT);
        peer.options.total_connection_timeout = Some(TOTAL_CONNECT_TIMEOUT);
        if http2 {
            peer.options.alpn = ALPN::H2;
        }
        Ok(Box::new(peer))
    }

    /// The path and query the target is sent, under its base path.
    fn target_path(&self) -> String {
        format!("{}{}", self.target.base_path, self.path)
    }

    /// Starts `span`'s span of an attempt to send the request, as `method`,
    /// on this hop.
    pub fn start_upstream(&self, span: &mut EdgeSpan, method: &str) {
        span.start_upstream(
            method,
            (self.addressed == Addressed::Service).then_some(self.service.as_str()),
            self.target.local,
            self.target.tls,
            &self.target.authority(),
            &self.target_path(),
        );
    }

    /// Rewrites `upstream` for the hop: its `Host`, its path under the
    /// target's base path, and `x-encore-service` or `x-encore-gateway`,
    /// which a remote container's gateway routes on and a local service has
    /// no use for. `x-encore-frontend` goes, whoever set it.
    pub fn rewrite(&self, upstream: &mut RequestHeader) -> pingora::Result<()> {
        upstream.insert_header("host", self.target.authority())?;
        upstream.remove_header(SERVICE_HEADER);
        upstream.remove_header(GATEWAY_HEADER);
        upstream.remove_header(FRONTEND_HEADER);
        match (self.target.local, self.addressed) {
            (true, _) => {}
            (false, Addressed::Service) => {
                upstream.insert_header(SERVICE_HEADER, self.service.as_str())?;
            }
            (false, Addressed::Gateway) => {
                upstream.insert_header(GATEWAY_HEADER, self.service.as_str())?;
            }
        }
        let path = self.target_path();
        let uri: Uri = path.parse().or_err(
            ErrorType::InternalError,
            "forwarded path is not a valid uri",
        )?;
        upstream.set_uri(uri);
        Ok(())
    }
}

/// The error for a phase that finds the context missing what an earlier phase
/// decides.
///
/// Pingora runs the phases in a fixed order, so this cannot happen unless a
/// change here breaks what that order relies on. The request then fails with a
/// 500 through `fail_to_proxy` and is logged, rather than a panic dropping the
/// connection without a response or a log line.
pub(super) fn out_of_order(what: &'static str) -> Box<pingora::Error> {
    pingora::Error::explain(ErrorType::InternalError, what)
}

/// A request's path and query, as it arrived.
pub(super) fn path_and_query(req: &RequestHeader) -> String {
    req.uri
        .path_and_query()
        .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string())
}

/// The host a proxy says the request was first sent to: the first of
/// `x-forwarded-host`.
pub(crate) fn forwarded_host_of(req: &RequestHeader) -> Option<String> {
    req.headers
        .get("x-forwarded-host")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split(',').next())
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(str::to_string)
}

/// Answers a request directly with an error, letting `decorate` add headers
/// (CORS) first, naming the trace of `span`, the request's, when it has one.
///
/// The body is an error as Encore's API servers write one, `{"code",
/// "message", "details"}`, with `code` one of Encore's error codes, so a
/// caller's SDK reads the gateway's errors as it reads a service's.
pub(crate) async fn respond_error(
    session: &mut Session,
    span: Option<&EdgeSpan>,
    status: u16,
    code: &str,
    message: &str,
    decorate: impl FnOnce(&RequestHeader, &mut ResponseHeader) -> pingora::Result<()>,
) -> pingora::Result<()> {
    let body = error_body(code, message);
    respond_with(session, span, status, "application/json", &body, decorate).await
}

/// An error in Encore's JSON form as a response not yet written, for a
/// caller with more to do to it first: run Middleware's `response` hooks,
/// apply CORS. [`write_response`] writes it.
pub(super) fn error_response(
    status: u16,
    code: &str,
    message: &str,
) -> pingora::Result<(ResponseHeader, Bytes)> {
    let body = Bytes::from(error_body(code, message));
    let mut resp = ResponseHeader::build(status, None)?;
    resp.insert_header(http::header::CONTENT_TYPE, "application/json")?;
    resp.insert_header(http::header::CONTENT_LENGTH, body.len())?;
    Ok((resp, body))
}

/// Writes `resp` and `body` as the request's answer, closing the connection
/// after it if the request's body is unread.
pub(super) async fn write_response(
    session: &mut Session,
    resp: ResponseHeader,
    body: Bytes,
) -> pingora::Result<()> {
    crate::close_if_body_unread(session);
    session.write_response_header(Box::new(resp), false).await?;
    session.write_response_body(Some(body), true).await?;
    Ok(())
}

/// An error in Encore's JSON form, with its fields in the order the SDK
/// writes them.
fn error_body(code: &str, message: &str) -> Vec<u8> {
    let string = |s: &str| serde_json::Value::from(s).to_string();
    format!(
        r#"{{"code":{},"message":{},"details":null}}"#,
        string(code),
        string(message)
    )
    .into_bytes()
}

/// The status a proxying error answers with.
pub(super) fn error_status(e: &pingora::Error) -> u16 {
    match e.etype() {
        ErrorType::HTTPStatus(code) => *code,
        _ => match e.esource() {
            ErrorSource::Upstream => 502,
            ErrorSource::Downstream => 400,
            ErrorSource::Internal | ErrorSource::Unset => 500,
        },
    }
}

/// The Encore error code and message a proxying error answers with, at
/// `status`.
///
/// An error the gateway raises with a status says what to tell the caller.
/// Any other is described by its status alone, with the code the SDK reads it
/// as and that code's message: its context names addresses and internals,
/// which only the request log gets. A 502, an upstream that cannot be
/// reached, is `unavailable`.
pub(super) fn error_reply(status: u16, e: &pingora::Error) -> (&'static str, &str) {
    let (code, message) = match status {
        400 => ("invalid_argument", "the request is invalid"),
        404 => ("not_found", "the requested resource was not found"),
        502 | 503 => ("unavailable", "the service is currently unavailable"),
        504 => ("deadline_exceeded", "the operation timed out"),
        s if s >= 500 => ("internal", "an internal error occurred"),
        _ => ("unknown", "an unknown error occurred"),
    };
    match (e.etype(), &e.context) {
        (ErrorType::HTTPStatus(_), Some(context)) => (code, context.as_str()),
        _ => (code, message),
    }
}

/// Answers a request directly with `status` and a `content_type` body,
/// letting `decorate` add headers (CORS) first, naming the trace of `span`,
/// the request's, when it has one.
pub(super) async fn respond_with(
    session: &mut Session,
    span: Option<&EdgeSpan>,
    status: u16,
    content_type: &str,
    body: &[u8],
    decorate: impl FnOnce(&RequestHeader, &mut ResponseHeader) -> pingora::Result<()>,
) -> pingora::Result<()> {
    let mut resp = ResponseHeader::build(status, None)?;
    resp.insert_header(http::header::CONTENT_TYPE, content_type)?;
    resp.insert_header(http::header::CONTENT_LENGTH, body.len())?;
    decorate(session.req_header(), &mut resp)?;
    if let Some(span) = span {
        span.name_trace(&mut resp)?;
    }
    crate::close_if_body_unread(session);
    session.write_response_header(Box::new(resp), false).await?;
    session
        .write_response_body(Some(Bytes::copy_from_slice(body)), true)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_overlapping_lookups_for_the_same_authority_are_shared() {
        let lookups = Lookups::default();
        let authority = "localhost:8080";
        let first = lookups.pending(authority);
        assert!(!Arc::ptr_eq(&first, &lookups.pending("localhost:8081")));
        assert!(!Arc::ptr_eq(&first, &lookups.pending("other:8080")));

        // Keep the lookup pending until both callers have joined it. Return
        // a distinct address so the system resolver cannot satisfy the test.
        let addr = "192.0.2.1:8080".parse().unwrap();
        let (_, a, b) = tokio::join!(
            biased;
            first.get_or_init(|| async {
                tokio::task::yield_now().await;
                Ok(addr)
            }),
            lookups.resolve(authority),
            lookups.resolve(authority),
        );
        assert_eq!(a, Ok(addr));
        assert_eq!(b, Ok(addr));

        // Even while previous callers hold the result, the next request
        // must resolve again. Failures aren't cached either.
        let next = lookups.pending(authority);
        assert!(!Arc::ptr_eq(&first, &next));
        next.set(Err("lookup failed".into())).unwrap();
        assert!(!Arc::ptr_eq(&next, &lookups.pending(authority)));
    }

    #[tokio::test]
    async fn literal_addresses_bypass_lookups() {
        let lookups = Lookups::default();
        for authority in ["127.0.0.1:8000", "[::1]:8000"] {
            assert_eq!(
                lookups.resolve(authority).await,
                Ok(authority.parse().unwrap())
            );
        }
        assert!(lookups.0.lock().unwrap().is_empty());
    }
}
