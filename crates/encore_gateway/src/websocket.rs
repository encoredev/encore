//! What a browser sends with a WebSocket's handshake: headers, as a
//! subprotocol, and the page's origin.
//!
//! # Headers
//!
//! A page cannot set the headers of a WebSocket it opens, only the
//! subprotocols it offers, so Encore's clients pass them as one: the prefix
//! [`HEADERS_PROTOCOL`] and the headers, as a JSON object in unpadded
//! URL-safe base64, as in Encore v1. The gateway turns it back into headers
//! before anything reads the request, so that its Middleware, its spans and
//! the service see what any other client sends. Its spans would otherwise
//! record credentials within a header that is not known to hold any.
//!
//! # Origin
//!
//! A browser lets any page open a WebSocket to any host, with its cookies
//! for the host, and applies no CORS to it: it only says where the page is
//! from, in `Origin`. So the gateway applies its policy itself (gateway ADR
//! 0006), or a page of another site would act as whoever visits it.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http::header::{HeaderName, HeaderValue, ORIGIN, SEC_WEBSOCKET_PROTOCOL, UPGRADE};
use pingora::http::RequestHeader;

use pingora::proxy::Session;

use crate::container::forward::respond_error;
use crate::cors;
use crate::cors::cors_headers_config::CorsHeadersConfig;
use crate::edge::EdgeSpan;

/// The prefix of the subprotocol that carries headers.
const HEADERS_PROTOCOL: &str = "encore.dev.headers.";

/// Moves the headers `req`'s subprotocols carry into its headers. The other
/// subprotocols are left as they are. On an error, which says what the client
/// got wrong, the subprotocols are removed.
pub(crate) fn unpack_headers(req: &mut RequestHeader) -> Result<(), &'static str> {
    let carried = req
        .headers
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .any(|v| contains(v.as_bytes(), HEADERS_PROTOCOL.as_bytes()));
    if !carried {
        return Ok(());
    }
    let offered: Vec<HeaderValue> = req
        .headers
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .cloned()
        .collect();
    req.remove_header(&SEC_WEBSOCKET_PROTOCOL);

    let mut kept = Vec::new();
    let mut headers = Vec::new();
    for value in &offered {
        let value = value.to_str().map_err(|_| INVALID)?;
        for protocol in value.split(',').map(str::trim) {
            match protocol.strip_prefix(HEADERS_PROTOCOL) {
                Some(data) => headers.extend(decode(data)?),
                None => kept.push(protocol),
            }
        }
    }
    if !kept.is_empty() {
        req.insert_header(SEC_WEBSOCKET_PROTOCOL, kept.join(", "))
            .map_err(|_| INVALID)?;
    }
    for (name, value) in headers {
        req.append_header(name, value).map_err(|_| INVALID)?;
    }
    Ok(())
}

const INVALID: &str = "the headers passed as a WebSocket subprotocol are invalid";

fn decode(data: &str) -> Result<Vec<(HeaderName, HeaderValue)>, &'static str> {
    let json = URL_SAFE_NO_PAD.decode(data).map_err(|_| INVALID)?;
    let headers: BTreeMap<String, String> = serde_json::from_slice(&json).map_err(|_| INVALID)?;
    headers
        .into_iter()
        .map(|(name, value)| {
            let name = HeaderName::try_from(name).map_err(|_| INVALID)?;
            let value = HeaderValue::try_from(value).map_err(|_| INVALID)?;
            if forbidden(name.as_str()) {
                return Err("a header passed as a WebSocket subprotocol may not be set that way");
            }
            Ok((name, value))
        })
        .collect()
}

/// Why `policy` does not let the page that sent `req`, a WebSocket's
/// handshake addressed to `host`, open it; `None` when it does, and for any
/// other request.
///
/// A page of the gateway's own host may, and so may a client that names no
/// origin, which is no browser. A page of another origin may if a request
/// from it would be let through with what the handshake carries: with
/// cookies, or an `Authorization`, only one allowed credentials. With the
/// policy off it is the service's to say, as CORS is (gateway ADR 0006).
pub(crate) fn origin_refusal(
    req: &RequestHeader,
    host: Option<&str>,
    policy: &CorsHeadersConfig,
) -> pingora::Result<Option<String>> {
    if !policy.is_on() || !is_websocket(req) {
        return Ok(None);
    }
    let Some(origin) = req.headers.get(ORIGIN) else {
        return Ok(None);
    };
    if let (Ok(origin), Some(host)) = (origin.to_str(), host)
        && same_host(origin, host)
    {
        return Ok(None);
    }
    cors::sender_refusal(req, policy)
}

/// Answers a handshake [`origin_refusal`] refuses, saying `why`. The span
/// says so too, and the log, as for any answer of the policy's.
pub(crate) async fn refuse(
    session: &mut Session,
    span: Option<&EdgeSpan>,
    policy: &CorsHeadersConfig,
    why: &str,
) -> pingora::Result<()> {
    // It was opened for the WebSocket, and is of no other use.
    session.set_keepalive(None);
    let message = format!("the gateway does not let this page open a WebSocket: {why}");
    respond_error(
        session,
        span,
        403,
        "permission_denied",
        &message,
        |req, resp| policy.apply(req, resp, span),
    )
    .await?;
    if let Some(span) = span {
        span.cors_refused(why.to_string());
    }
    Ok(())
}

/// Whether `req` is a WebSocket's handshake.
fn is_websocket(req: &RequestHeader) -> bool {
    req.headers.get_all(UPGRADE).iter().any(|v| {
        v.as_bytes()
            .split(|&b| b == b',')
            .any(|token| token.trim_ascii().eq_ignore_ascii_case(b"websocket"))
    })
}

/// Whether a page of `origin` is of `host`, a `Host` header: a port left out
/// is its scheme's. The scheme the request came by is not known behind a load
/// balancer that terminates TLS, and not compared.
pub(crate) fn same_host(origin: &str, host: &str) -> bool {
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    let default = match scheme {
        "https" => ":443",
        "http" => ":80",
        _ => return false,
    };
    let bare = |s: &str| {
        let s = s.to_ascii_lowercase();
        s.strip_suffix(default).map(str::to_string).unwrap_or(s)
    };
    bare(authority) == bare(host.trim())
}

/// Whether a page may not set the header `name` (lowercase): those a browser
/// keeps to itself on any request
/// (<https://developer.mozilla.org/en-US/docs/Glossary/Forbidden_request_header>),
/// which tell the gateway how to read the message and whose it is, those a
/// proxy tells it the same with, and Encore's own. Each spelled with `_`
/// for any `-` too, which an app served through WSGI reads as the same
/// header.
fn forbidden(name: &str) -> bool {
    let name = name.replace('_', "-");
    let name = name.as_str();
    const FORBIDDEN: &[&str] = &[
        "accept-charset",
        "accept-encoding",
        "access-control-request-headers",
        "access-control-request-method",
        "connection",
        "content-length",
        "cookie",
        "cookie2",
        "date",
        "dnt",
        "expect",
        "forwarded",
        "host",
        "keep-alive",
        "origin",
        "permissions-policy",
        "referer",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "via",
    ];
    FORBIDDEN.contains(&name)
        || ["sec-", "proxy-", "x-encore-", "x-forwarded-"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use encore_runtimecfg::pb;

    use super::*;

    fn request(protocols: &[&str]) -> RequestHeader {
        let mut req = RequestHeader::build("GET", b"/chat", None).unwrap();
        for p in protocols {
            req.append_header("sec-websocket-protocol", *p).unwrap();
        }
        req
    }

    fn pack(json: &str) -> String {
        format!("{HEADERS_PROTOCOL}{}", URL_SAFE_NO_PAD.encode(json))
    }

    fn values(req: &RequestHeader, name: &str) -> Vec<String> {
        req.headers
            .get_all(name)
            .iter()
            .map(|v| v.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn headers_in_a_subprotocol_become_headers() {
        let packed = pack(r#"{"Authorization":"Bearer t","X-Room":"1"}"#);
        let mut req = request(&["other", &format!("encore-ws, {packed}")]);
        unpack_headers(&mut req).unwrap();
        assert_eq!(values(&req, "authorization"), ["Bearer t"]);
        assert_eq!(values(&req, "x-room"), ["1"]);
        assert_eq!(values(&req, "sec-websocket-protocol"), ["other, encore-ws"]);

        // Alone, it leaves no subprotocol.
        let mut req = request(&[&pack("{}")]);
        unpack_headers(&mut req).unwrap();
        assert!(values(&req, "sec-websocket-protocol").is_empty());
    }

    #[test]
    fn other_subprotocols_are_left_as_they_are() {
        let offered = ["a", "b1,b2", "c"];
        let mut req = request(&offered);
        unpack_headers(&mut req).unwrap();
        assert_eq!(values(&req, "sec-websocket-protocol"), offered);
    }

    #[test]
    fn refuses_what_a_page_may_not_set() {
        for name in [
            "Cookie",
            "Host",
            "Origin",
            "Upgrade",
            "Content-Length",
            "Sec-Fetch-Site",
            "Proxy-Authorization",
            "Forwarded",
            "X-Forwarded-Host",
            "X-Encore-Service",
            "x-encore-meta-caller",
            "x_encore_meta_ctx_user",
            "x_encore-meta_ctx-user",
            "x_forwarded_host",
        ] {
            let mut req = request(&[&pack(&format!(r#"{{"{name}":"x"}}"#))]);
            assert!(unpack_headers(&mut req).is_err(), "{name}");
            assert!(values(&req, name).is_empty(), "{name}");
            // Nor is what it said kept, where a span would record it.
            assert!(values(&req, "sec-websocket-protocol").is_empty());
        }
    }

    #[test]
    fn refuses_what_is_no_headers() {
        for packed in [
            format!("{HEADERS_PROTOCOL}!!!"),
            pack("no json"),
            pack(r#"{"x":1}"#),
            pack(r#"{"not a name":"x"}"#),
            pack("{\"x\":\"a\\nb\"}"),
        ] {
            let mut req = request(&[&format!("encore-ws, {packed}")]);
            assert_eq!(unpack_headers(&mut req), Err(INVALID), "{packed}");
        }
    }

    /// `app.example.com` allowed with credentials, and `public.example.com`
    /// without.
    fn policy(cfg: pb::gateway::Cors) -> CorsHeadersConfig {
        cors::config(
            &pb::gateway::Cors {
                allowed_origins_with_credentials: pb::credentialed(["https://app.example.com"]),
                allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                    allowed_origins: vec!["https://public.example.com".to_string()],
                }),
                ..cfg
            },
            cors::MetaHeaders::none(),
        )
        .unwrap()
    }

    /// Why `policy` refuses a handshake with `headers` sent to
    /// `api.example.com`.
    fn refused(policy: &CorsHeadersConfig, headers: &[(&'static str, &str)]) -> Option<String> {
        let mut req = request(&[]);
        req.append_header("upgrade", "WebSocket").unwrap();
        for (name, value) in headers {
            req.append_header(*name, *value).unwrap();
        }
        origin_refusal(&req, Some("api.example.com"), policy).unwrap()
    }

    #[test]
    fn a_page_of_an_origin_not_allowed_is_refused() {
        let cors = policy(Default::default());
        for origin in [
            "https://evil.example",
            // Of the host only to a careless comparison.
            "https://api.example.com.evil.example",
            "https://evil.example/api.example.com",
            "https://evil-api.example.com",
            "https://api.example.com:8443",
            "https://api.example.com:80",
            "ftp://api.example.com",
            "null",
        ] {
            assert_eq!(
                refused(&cors, &[("origin", origin)]).as_deref(),
                Some("origin not allowed"),
                "{origin}"
            );
        }
    }

    #[test]
    fn a_page_of_the_gateways_own_host_is_not() {
        let cors = policy(Default::default());
        for origin in [
            "https://api.example.com",
            "https://API.example.com:443",
            "http://api.example.com:80",
        ] {
            assert_eq!(
                refused(&cors, &[("origin", origin), ("cookie", "session=1")]),
                None,
                "{origin}"
            );
        }
        // Nor one of a client that is no browser.
        assert_eq!(refused(&cors, &[("cookie", "session=1")]), None);

        for (host, origin, same) in [
            ("localhost:4000", "http://localhost:4000", true),
            ("localhost:4000", "http://localhost:3000", false),
            ("api.example.com:443", "https://api.example.com", true),
            ("[::1]:4000", "http://[::1]:4000", true),
        ] {
            assert_eq!(same_host(origin, host), same, "{host} {origin}");
        }
    }

    #[test]
    fn credentials_need_an_origin_allowed_them() {
        let cors = policy(Default::default());
        let (app, public) = (
            ("origin", "https://app.example.com"),
            ("origin", "https://public.example.com"),
        );
        assert_eq!(refused(&cors, &[public]), None);
        assert_eq!(refused(&cors, &[app, ("cookie", "session=1")]), None);
        for credentials in [("cookie", "session=1"), ("authorization", "Bearer t")] {
            let why = refused(&cors, &[public, credentials]).expect("refused");
            assert!(why.contains("not allowed with credentials"), "{why}");
        }

        // With every origin allowed, none is with credentials.
        let any = cors::config(&Default::default(), cors::MetaHeaders::none()).unwrap();
        let evil = ("origin", "https://evil.example");
        assert_eq!(refused(&any, &[evil]), None);
        assert!(refused(&any, &[evil, ("cookie", "session=1")]).is_some());

        // Nor where no credentials are allowed at all.
        let none = policy(pb::gateway::Cors {
            disable_credentials: true,
            ..Default::default()
        });
        assert_eq!(refused(&none, &[app]), None);
        assert!(refused(&none, &[app, ("cookie", "session=1")]).is_some());
    }

    #[test]
    fn only_a_websockets_origin_is_the_gateways_to_refuse() {
        let cors = policy(Default::default());
        let mut req = request(&[]);
        req.append_header("origin", "https://evil.example").unwrap();
        assert_eq!(origin_refusal(&req, None, &cors).unwrap(), None);
        req.append_header("upgrade", "h2c").unwrap();
        assert_eq!(origin_refusal(&req, None, &cors).unwrap(), None);
        // Whatever else it asks to be upgraded to.
        req.append_header("upgrade", "foo, WEBSOCKET").unwrap();
        assert!(origin_refusal(&req, None, &cors).unwrap().is_some());

        let off = policy(pb::gateway::Cors {
            disabled: true,
            ..Default::default()
        });
        assert_eq!(refused(&off, &[("origin", "https://evil.example")]), None);
    }
}
