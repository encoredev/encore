//! Recording and logging CORS policy decisions.
//!
//! Rejected CORS requests record `encore.cors.refusal` on the request's edge
//! span and log at `debug`; allowed decisions log at `trace`. All logs use
//! target [`TARGET`] (enabling filters like `encore_gateway::cors=debug`)
//! within the active span context, including request type (preflight vs
//! regular), origin, requested method/headers, verdict, set headers, and any
//! replaced service headers.

use http::header::{ACCESS_CONTROL_REQUEST_HEADERS, ORIGIN, VARY};
use http::{HeaderMap, HeaderName};
use pingora::http::{RequestHeader, ResponseHeader};
use tracing::Level;

use super::{Refusal, preflight_method, refusal, request_has_creds};
use crate::edge::{self, EdgeSpan};

/// The target of the lines explaining CORS answers.
pub const TARGET: &str = "encore_gateway::cors";

/// Whether every answer is logged, not only those the browser refuses.
pub(super) fn logs_every_answer() -> bool {
    tracing::enabled!(target: TARGET, Level::TRACE)
}

/// Whether any answer is logged: those the browser refuses are, at `debug`.
pub(super) fn logs_refusals() -> bool {
    tracing::enabled!(target: TARGET, Level::DEBUG)
}

/// Records on `span` why the browser refuses `resp`, the policy's answer to
/// `req`, if it does, and logs the answer in its context, as the module
/// says. `replaced` is the service's CORS headers the answer replaced, as
/// [`headers`] gives them.
pub(crate) fn explain(
    req: &RequestHeader,
    resp: &ResponseHeader,
    replaced: &str,
    span: Option<&EdgeSpan>,
) {
    let preflight = preflight_method(req);
    let kind = match preflight {
        Some(_) => "preflight",
        None => "request",
    };
    let Some(origin) = req.headers.get(ORIGIN).map(|o| lossy(o.as_bytes())) else {
        if logs_every_answer() {
            edge::in_context(span.map(EdgeSpan::context), || {
                tracing::trace!(
                    target: TARGET,
                    method = %req.method,
                    "CORS {kind} without Origin: not a cross-origin request"
                )
            });
        }
        return;
    };
    let reason = refusal(req, resp).map(|refusal| reason(&refusal, req));
    if let (Some(reason), Some(span)) = (&reason, span) {
        span.cors_refused(reason.clone());
    }
    let enabled = match reason {
        Some(_) => logs_refusals(),
        None => logs_every_answer(),
    };
    if !enabled {
        return;
    }

    let verdict = match &reason {
        None => format!("CORS {kind} from {origin} allowed"),
        Some(reason) => format!("CORS {kind} from {origin} refused: {reason}"),
    };
    let requested_method = preflight.map(|m| lossy(m.as_bytes()));
    let requested_headers = preflight
        .is_some()
        .then(|| headers_named(&req.headers, ACCESS_CONTROL_REQUEST_HEADERS))
        .filter(|h| !h.is_empty());
    let set = headers(&resp.headers, |name| {
        name.as_str().starts_with("access-control-") || name == VARY
    });
    let replaced = (!replaced.is_empty()).then_some(replaced);
    let credentials = request_has_creds(req);
    // The same line, at a level the macro names.
    macro_rules! log {
        ($macro:ident) => {
            tracing::$macro!(
                target: TARGET,
                origin = %origin,
                method = %req.method,
                requested_method = requested_method.as_deref(),
                requested_headers = requested_headers.as_deref(),
                credentials,
                headers = %set,
                replaced,
                "{verdict}"
            )
        };
    }
    edge::in_context(span.map(EdgeSpan::context), || match reason {
        Some(_) => log!(debug),
        None => log!(trace),
    });
}

/// Why the browser refuses the answer to `req`, in words.
pub(super) fn reason(refusal: &Refusal, req: &RequestHeader) -> String {
    match refusal {
        Refusal::Origin if request_has_creds(req) => "origin not allowed with credentials, \
             which the request carries (Authorization or Cookie)"
            .to_string(),
        Refusal::Origin => "origin not allowed".to_string(),
        Refusal::Method(method) => format!("method {method} not allowed"),
        Refusal::Headers(names) => format!("headers {} not allowed", names.join(", ")),
        Refusal::PrivateNetwork => "private network access not allowed".to_string(),
    }
}

/// Each of `headers` `pick` picks, as `name: value`, `; ` between.
pub(super) fn headers(headers: &HeaderMap, pick: impl Fn(&HeaderName) -> bool) -> String {
    headers
        .iter()
        .filter(|(name, _)| pick(name))
        .map(|(name, value)| format!("{name}: {}", lossy(value.as_bytes())))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Every value of the `name` headers in `headers`, `, ` between.
fn headers_named(headers: &HeaderMap, name: HeaderName) -> String {
    headers
        .get_all(name)
        .iter()
        .map(|value| lossy(value.as_bytes()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}
