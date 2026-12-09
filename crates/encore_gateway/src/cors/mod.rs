//! CORS policy, derived from a gateway's runtime configuration.
//!
//! Copied from `runtimes/core/src/api/cors` (tests included) so the new stack
//! owns CORS outright rather than reaching into the legacy runtime;
//! [`cors_headers_config`] is already written against pingora's header types.
//! Since, it differs (gateway ADR 0006): the gateway's headers replace a
//! service's, `*` is answered as `*`, no origin is allowed credentials but
//! those listed, and the policy may be off altogether.

use anyhow::Context;
use encore_runtimecfg::pb;
use encore_runtimecfg::pb::gateway::CorsAllowedOrigins;
use http::header::{ACCESS_CONTROL_REQUEST_HEADERS, AUTHORIZATION, COOKIE};
use http::{HeaderName, HeaderValue};
use std::collections::HashSet;
use std::str::FromStr;

use self::cors_headers_config::{Allowed, CorsHeadersConfig, ensure_usable_cors_rules};

pub mod cors_headers_config;
mod explain;
pub mod simulate;

pub(crate) use self::explain::explain;

#[cfg(test)]
mod tests;

/// The headers every policy allows a request to send.
#[allow(clippy::declare_interior_mutable_const)]
pub const ALWAYS_ALLOWED_HEADERS: [HeaderName; 8] = [
    HeaderName::from_static("accept"),
    HeaderName::from_static("authorization"),
    HeaderName::from_static("content-type"),
    HeaderName::from_static("origin"),
    HeaderName::from_static("user-agent"),
    HeaderName::from_static("x-correlation-id"),
    HeaderName::from_static("x-request-id"),
    HeaderName::from_static("x-requested-with"),
];

#[allow(clippy::declare_interior_mutable_const)]
pub const ALWAYS_EXPOSED_HEADERS: [HeaderName; 3] = [
    HeaderName::from_static("x-request-id"),
    HeaderName::from_static("x-correlation-id"),
    HeaderName::from_static("x-encore-trace-id"),
];

/// Whether `resp`, the policy's answer to `req`, lets the browser through:
/// as `refusal` decides, which says why not.
pub fn allowed(req: &pingora::http::RequestHeader, resp: &pingora::http::ResponseHeader) -> bool {
    refusal(req, resp).is_none()
}

/// Why a browser refuses `resp`, the policy's answer to `req`; `None` when it
/// lets it through. A request without `Origin` is no CORS request, and one
/// with it needs `Access-Control-Allow-Origin`. A preflight (`OPTIONS` with
/// `Access-Control-Request-Method`) also needs, as the Fetch standard's
/// CORS-preflight fetch checks: its method in `Access-Control-Allow-Methods`
/// unless CORS-safelisted, each of its `Access-Control-Request-Headers` in
/// `Access-Control-Allow-Headers` (case-insensitive), and
/// `Access-Control-Allow-Private-Network: true` if it asks for private network
/// access. `*` grants any method or header but `authorization`; a response
/// allowing credentials may answer a credentialed request, for which `*` is
/// literal, so there it grants nothing.
pub(crate) fn refusal(
    req: &pingora::http::RequestHeader,
    resp: &pingora::http::ResponseHeader,
) -> Option<Refusal> {
    use http::header::{
        ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS,
        ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN, ORIGIN,
    };
    if !req.headers.contains_key(ORIGIN) {
        return None;
    }
    if !resp.headers.contains_key(ACCESS_CONTROL_ALLOW_ORIGIN) {
        return Some(Refusal::Origin);
    }
    let method = preflight_method(req)?;
    let is_true = |name| {
        resp.headers
            .get(name)
            .is_some_and(|v| v.as_bytes() == b"true")
    };
    let wildcard = !is_true(ACCESS_CONTROL_ALLOW_CREDENTIALS);

    let methods: Vec<&[u8]> = list(&resp.headers, ACCESS_CONTROL_ALLOW_METHODS).collect();
    let method = method.as_bytes();
    let method_ok = matches!(method, b"GET" | b"HEAD" | b"POST")
        || methods.contains(&method)
        || (wildcard && methods.contains(&b"*".as_slice()));
    if !method_ok {
        return Some(Refusal::Method(
            String::from_utf8_lossy(method).into_owned(),
        ));
    }

    let granted: Vec<&[u8]> = list(&resp.headers, ACCESS_CONTROL_ALLOW_HEADERS).collect();
    let refused: Vec<String> = list(&req.headers, ACCESS_CONTROL_REQUEST_HEADERS)
        .filter(|name| {
            !(granted.iter().any(|g| g.eq_ignore_ascii_case(name))
                || (wildcard
                    && !name.eq_ignore_ascii_case(b"authorization")
                    && granted.contains(&b"*".as_slice())))
        })
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect();
    if !refused.is_empty() {
        return Some(Refusal::Headers(refused));
    }

    let private_network_ok = req
        .headers
        .get("access-control-request-private-network")
        .is_none_or(|v| v.as_bytes() != b"true")
        || is_true(http::HeaderName::from_static(
            "access-control-allow-private-network",
        ));
    if !private_network_ok {
        return Some(Refusal::PrivateNetwork);
    }
    None
}

/// [`refusal`], in words.
pub(crate) fn refusal_reason(
    req: &pingora::http::RequestHeader,
    resp: &pingora::http::ResponseHeader,
) -> Option<String> {
    refusal(req, resp).map(|refusal| explain::reason(&refusal, req))
}

/// Why `policy` does not let a page of `req`'s `Origin` send `req` with what
/// it carries; `None` when it does. With cookies or an `Authorization`, only
/// an origin allowed credentials may, as the policy's own answer says;
/// without, any origin allowed without them. With cookies, the answer must
/// allow credentials too, which one whose policy disables them does not. A
/// request without an `Origin` is not judged, and is `None`.
pub(crate) fn sender_refusal(
    req: &pingora::http::RequestHeader,
    policy: &CorsHeadersConfig,
) -> pingora::Result<Option<String>> {
    let mut resp = pingora::http::ResponseHeader::build(200, None)?;
    policy.set_headers(req, &mut resp)?;
    Ok(refusal_reason(req, &resp).or_else(|| {
        req.headers
            .contains_key(COOKIE)
            .then(|| simulate::credentials_refusal(&resp))
            .flatten()
    }))
}

/// The method a preflight asks about: its `Access-Control-Request-Method`,
/// for an `OPTIONS` request with one. `None` for any other request, which is
/// no preflight.
pub(crate) fn preflight_method(req: &pingora::http::RequestHeader) -> Option<&HeaderValue> {
    match req.method == http::Method::OPTIONS {
        true => req.headers.get(http::header::ACCESS_CONTROL_REQUEST_METHOD),
        false => None,
    }
}

/// What makes a browser refuse the policy's answer to a CORS request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The answer has no `Access-Control-Allow-Origin`: the origin is not
    /// allowed, or not with the credentials the request carries.
    Origin,
    /// A preflight's method is not among those allowed.
    Method(String),
    /// These of a preflight's `Access-Control-Request-Headers` are not among
    /// those allowed.
    Headers(Vec<String>),
    /// A preflight asks for private network access, which is not allowed.
    PrivateNetwork,
}

/// The comma-separated items of every `name` header in `headers`, trimmed,
/// empty ones skipped.
fn list(headers: &http::HeaderMap, name: HeaderName) -> impl Iterator<Item = &[u8]> {
    headers
        .get_all(name)
        .into_iter()
        .flat_map(|v| v.as_bytes().split(|&b| b == b','))
        .map(|item| item.trim_ascii())
        .filter(|item| !item.is_empty())
}

/// The policy `cfg` describes, with `meta`'s headers allowed and exposed.
///
/// An origin is allowed:
///
/// - **with credentials** if the credentialed list allows it, answered with
///   the origin and `Access-Control-Allow-Credentials: true`. Such an origin
///   is allowed without credentials too: a browser's preflight for a request
///   with cookies carries none.
/// - **without** if the uncredentialed list does: answered `*` when that list
///   allows every origin, as a browser then refuses the answer to a
///   credentialed request, which it should; or the origin itself, when an
///   entry or a pattern of one matched it.
///
/// `cfg.disabled` gives [`CorsHeadersConfig::off`].
pub fn config(cfg: &pb::gateway::Cors, meta: MetaHeaders) -> anyhow::Result<CorsHeadersConfig> {
    if cfg.disabled {
        return Ok(CorsHeadersConfig::off());
    }
    let allow_any_headers = cfg.extra_allowed_headers.iter().any(|val| val == "*");

    let allow_headers = if allow_any_headers {
        cors_headers_config::AllowHeaders::mirror_request()
    } else {
        let mut allowed_headers = cfg
            .extra_allowed_headers
            .iter()
            .map(|s| HeaderName::from_str(s))
            .collect::<Result<Vec<_>, _>>()
            .context("failed to parse extra allowed headers")?;
        #[allow(clippy::borrow_interior_mutable_const)]
        allowed_headers.extend_from_slice(&ALWAYS_ALLOWED_HEADERS);
        allowed_headers.extend(meta.allow_headers);

        cors_headers_config::AllowHeaders::list(allowed_headers)
    };

    let mut exposed_headers = cfg
        .extra_exposed_headers
        .iter()
        .map(|s| HeaderName::from_str(s))
        .collect::<Result<Vec<_>, _>>()
        .context("failed to parse extra exposed headers")?;
    #[allow(clippy::borrow_interior_mutable_const)]
    exposed_headers.extend_from_slice(&ALWAYS_EXPOSED_HEADERS);
    exposed_headers.extend(meta.expose_headers);

    // A `*` among the credentialed origins allows none: there is no every
    // origin with credentials (gateway ADR 0006).
    if cfg.unsafe_all_origins() {
        tracing::warn!(
            "unsafe_allow_all_origins_with_credentials is ignored: credentials are allowed \
             only from the origins listed (gateway ADR 0006)"
        );
    }
    if cfg.credentialed_origins().iter().any(|o| o == "*") {
        tracing::warn!(
            "\"*\" among the origins allowed with credentials is ignored: credentials are \
             allowed only from the origins listed"
        );
    }
    let with_creds = std::sync::Arc::new(Origins::new(
        cfg.credentialed_origins()
            .iter()
            .filter(|o| *o != "*")
            .cloned(),
    ));
    let without_creds = match &cfg.allowed_origins_without_credentials {
        Some(CorsAllowedOrigins { allowed_origins }) => OriginSet::new(allowed_origins.to_vec()),
        None => OriginSet::All,
    };

    let creds_origins = with_creds.clone();
    let decide = move |origin: &HeaderValue, req: &http::request::Parts| {
        let origin = origin.to_str().ok()?;
        if creds_origins.allows(origin) {
            return Some(Allowed::Origin);
        }
        if request_has_creds(req) {
            return None;
        }
        match &without_creds {
            OriginSet::All => Some(Allowed::Any),
            OriginSet::Some(origins) => origins.allows(origin).then_some(Allowed::Origin),
        }
    };
    // Only to an origin allowed credentials: told so, a browser sends a
    // request with cookies its preflight did not mention, and lets the page
    // read the response.
    let allow_credentials = match cfg.disable_credentials {
        true => cors_headers_config::AllowCredentials::from(false),
        false => cors_headers_config::AllowCredentials::predicate(move |origin, _| {
            origin
                .to_str()
                .is_ok_and(|origin| with_creds.allows(origin))
        }),
    };

    let config = CorsHeadersConfig::new()
        .allow_private_network(cfg.allow_private_network_access)
        .allow_headers(allow_headers)
        .expose_headers(cors_headers_config::ExposeHeaders::list(exposed_headers))
        .allow_credentials(allow_credentials)
        .allow_methods(cors_headers_config::AllowMethods::mirror_request())
        .allow_origin(cors_headers_config::AllowOrigin::decide(decide));

    ensure_usable_cors_rules(&config);
    Ok(config)
}

/// Whether `req` carries credentials, or, a preflight, asks to send them in
/// a header: `Authorization` or `Cookie`.
fn request_has_creds(req: &http::request::Parts) -> bool {
    if req.headers.contains_key(AUTHORIZATION) || req.headers.contains_key(COOKIE) {
        return true;
    }

    if req.method == http::method::Method::OPTIONS {
        return req
            .headers
            .get_all(ACCESS_CONTROL_REQUEST_HEADERS)
            .iter()
            .any(|val| {
                val.to_str()
                    .map(|val| {
                        val.split(",")
                            .map(|val| val.trim())
                            .any(|val| val == "authorization" || val == "cookie")
                    })
                    .unwrap_or(false)
            });
    }

    false
}

/// The origins allowed without credentials: every one, or those listed.
enum OriginSet {
    All,
    Some(Origins),
}

impl OriginSet {
    fn new(origins: Vec<String>) -> Self {
        if origins.iter().any(|o| o == "*") {
            return Self::All;
        }
        Self::Some(Origins::new(origins))
    }
}

/// Origins listed, each exact or a pattern with one `*`.
struct Origins(Vec<Origin>);

impl Origins {
    fn new(origins: impl IntoIterator<Item = String>) -> Self {
        Self(origins.into_iter().map(Origin::new).collect())
    }

    fn allows(&self, origin: &str) -> bool {
        let origin = origin.to_lowercase();
        self.0.iter().any(|o| o.matches(&origin))
    }
}

enum Origin {
    Exact(String),
    Wildcard { prefix: String, suffix: String },
}

impl Origin {
    /// `origin`, matched without regard to case, as a request's is.
    fn new(origin: String) -> Self {
        let origin = origin.to_lowercase();
        match origin.split_once('*') {
            Some((prefix, suffix)) => Self::Wildcard {
                prefix: prefix.to_string(),
                suffix: suffix.to_string(),
            },
            None => Self::Exact(origin),
        }
    }

    fn matches(&self, origin: &str) -> bool {
        match self {
            Self::Exact(exact) => origin == exact,
            Self::Wildcard { prefix, suffix } => {
                // Length must be greater than the prefix and suffix combined,
                // to ensure the wildcard matches at least one character.
                origin.len() > (prefix.len() + suffix.len())
                    && origin.starts_with(prefix)
                    && origin.ends_with(suffix)
            }
        }
    }
}

/// Headers a gateway must allow or expose because its endpoints' schemas use
/// them, beyond the always-allowed set and whatever the config adds.
///
/// These are the `static_allowed_headers` / `static_exposed_headers` of meta
/// v2's `GatewayCORS` — *computed* from the endpoint schemas exposed on a
/// gateway rather than authored. This crate takes them as given: it has no
/// view of endpoint schemas, so whoever builds the gateway config derives them
/// (the legacy runtime does it in `runtimes/core`'s `MetaHeaders::from_schema`).
#[derive(Debug, Clone, Default)]
pub struct MetaHeaders {
    pub allow_headers: HashSet<HeaderName>,
    pub expose_headers: HashSet<HeaderName>,
}

impl MetaHeaders {
    /// No schema-derived headers — only the always-allowed set and the
    /// config's own `extra_*` lists apply.
    pub fn none() -> Self {
        Self::default()
    }
}
