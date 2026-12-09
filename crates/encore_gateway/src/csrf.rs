//! Where a browser's unsafe request comes from (gateway ADR 0010).
//!
//! A browser lets a page of any site send a POST whose body is a form,
//! `text/plain` or untyped to any host, with the host's cookies, and asks no
//! preflight first: CORS only keeps the answer from the page. So the gateway
//! refuses a public request with an unsafe method that a browser sent from
//! another origin, unless the origin is trusted or the path is exempt, as
//! Go's `net/http.CrossOriginProtection` does. An origin is trusted if the
//! gateway's `csrf` lists it, or if its CORS policy allows it for what the
//! request carries: an origin may read the answer to a request it is allowed
//! to send, so it may send it.

use http::Method;
use http::header::{COOKIE, ORIGIN};
use pingora::http::RequestHeader;
use pingora::proxy::Session;

use encore_runtimecfg::csrf::{check_bypass_pattern, check_trusted_origin};
use encore_runtimecfg::pb;

use crate::container::forward::respond_error;
use crate::cors;
use crate::cors::cors_headers_config::CorsHeadersConfig;
use crate::cors::simulate::BrowserRequest;
use crate::edge::EdgeSpan;
use crate::middleware::PathMatch;
use crate::middleware::predicate::{PathPred, trim};
use crate::request_path;
use crate::websocket::same_host;

/// A gateway's CSRF check. The default is on, trusting only what its CORS
/// policy allows and exempting no path.
#[derive(Debug, Clone)]
pub struct CsrfPolicy {
    on: bool,
    /// Origins trusted besides those the CORS policy allows, as a browser
    /// sends `Origin`.
    trusted_origins: Vec<String>,
    /// The exempt paths, each as written and matched as Middleware's `path`
    /// predicates are.
    bypass: Vec<(String, PathPred)>,
}

impl Default for CsrfPolicy {
    fn default() -> Self {
        CsrfPolicy {
            on: true,
            trusted_origins: Vec::new(),
            bypass: Vec::new(),
        }
    }
}

impl CsrfPolicy {
    /// No check: `"csrf": false`.
    pub fn off() -> Self {
        CsrfPolicy {
            on: false,
            ..CsrfPolicy::default()
        }
    }

    /// The check a runtime config gives a gateway; the default when it gives
    /// none.
    pub fn from_proto(csrf: Option<&pb::gateway::Csrf>) -> anyhow::Result<Self> {
        let Some(csrf) = csrf else {
            return Ok(CsrfPolicy::default());
        };
        if csrf.disabled {
            return Ok(CsrfPolicy::off());
        }
        for origin in &csrf.trusted_origins {
            check_trusted_origin(origin)
                .map_err(|problem| anyhow::anyhow!("csrf.trusted_origins: {origin:?} {problem}"))?;
        }
        let bypass = csrf
            .insecure_bypass_patterns
            .iter()
            .map(|pattern| {
                check_bypass_pattern(pattern)
                    .and_then(|()| {
                        // As Go's `/a/` pattern, every path under it; any other
                        // is that path alone.
                        PathPred::compile(&match pattern.ends_with('/') {
                            true => PathMatch::Prefix(pattern.clone()),
                            false => PathMatch::Exact(pattern.clone()),
                        })
                    })
                    .map(|pred| (pattern.clone(), pred))
                    .map_err(|problem| {
                        anyhow::anyhow!("csrf.insecure_bypass_patterns: {pattern:?} {problem}")
                    })
            })
            .collect::<anyhow::Result<_>>()?;
        Ok(CsrfPolicy {
            on: true,
            trusted_origins: csrf.trusted_origins.clone(),
            bypass,
        })
    }

    /// Why the check refuses `req`, a public request for `path` as the
    /// gateway prepared it (ADR 0009), addressed to `host` as a proxy in front
    /// names it; `None` when it lets it through.
    pub(crate) fn refusal(
        &self,
        req: &RequestHeader,
        path: &str,
        host: Option<&str>,
        cors: &CorsHeadersConfig,
    ) -> pingora::Result<Option<String>> {
        Ok(match self.judge(req, path, host, cors)? {
            Verdict::Refused(why) => Some(why),
            _ => None,
        })
    }

    /// What the check makes of `req`, as [`Self::refusal`] takes it.
    pub fn judge(
        &self,
        req: &RequestHeader,
        path: &str,
        host: Option<&str>,
        cors: &CorsHeadersConfig,
    ) -> pingora::Result<Verdict> {
        let unchecked = |why: &str| Ok(Verdict::Unchecked(why.to_string()));
        if !self.on {
            return unchecked("the gateway's CSRF check is off");
        }
        if matches!(req.method, Method::GET | Method::HEAD | Method::OPTIONS) {
            return Ok(Verdict::Unchecked(format!("{} is not checked", req.method)));
        }
        // An `Origin` that is no text is sent by no browser, and trusted by
        // no one.
        let origin = req.headers.get(ORIGIN).map(|o| o.to_str().unwrap_or(""));
        match req.headers.get("sec-fetch-site").map(|s| s.as_bytes()) {
            Some(b"same-origin") => return unchecked("a page of the gateway's own origin sent it"),
            Some(b"none") => return unchecked("no page sent it (Sec-Fetch-Site: none)"),
            Some(_) => {}
            // A browser older than Sec-Fetch-Site, or no browser at all.
            None => match origin {
                None => return unchecked("no browser sent it: it has no Origin"),
                Some(origin) if host.is_some_and(|host| same_host(origin, host)) => {
                    return unchecked("a page of the gateway's own host sent it");
                }
                Some(_) => {}
            },
        }
        let refused = match origin {
            // Sent by another origin, which no `Origin` names: none is
            // trusted.
            None => format!("cross-origin {} without an Origin", req.method),
            Some(origin) => {
                if self.trusted_origins.iter().any(|trusted| trusted == origin) {
                    return Ok(Verdict::TrustedOrigin);
                }
                let untrusted = match cors.is_on() {
                    true => match cors::sender_refusal(req, cors)? {
                        None => return Ok(Verdict::AllowedByCors),
                        Some(why) => format!("the CORS policy does not allow it ({why})"),
                    },
                    false => "the gateway's CORS is off".to_string(),
                };
                format!(
                    "cross-origin {} from {origin}: origin not trusted, as {untrusted}",
                    req.method
                )
            }
        };
        if let Some(pattern) = self.exempting(path) {
            return Ok(Verdict::Exempt(pattern.to_string()));
        }
        Ok(Verdict::Refused(format!("{refused}, and path not exempt")))
    }

    /// The pattern exempting `path`, as the gateway prepared it, if one does:
    /// matched decoded, its trailing slash ignored, as the router and
    /// Middleware match it.
    fn exempting(&self, path: &str) -> Option<&str> {
        if self.bypass.is_empty() {
            return None;
        }
        let decoded = request_path::decoded(path);
        let path = trim(&decoded);
        self.bypass
            .iter()
            .find(|(_, pred)| pred.eval(path))
            .map(|(pattern, _)| pattern.as_str())
    }
}

/// What a gateway's CSRF check makes of a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Not judged, saying why: the check is off, the method is safe, or no
    /// page of another origin sent it.
    Unchecked(String),
    /// From an origin the check's `trusted_origins` lists.
    TrustedOrigin,
    /// From an origin the gateway's CORS policy allows for what it carries.
    AllowedByCors,
    /// From an origin not trusted, but to a path the pattern given exempts.
    Exempt(String),
    /// Refused, saying why.
    Refused(String),
}

/// What the check makes of `request`, a page's, as a browser sends it to
/// the gateway at `host` for `path`: from a page of the gateway's own host
/// it says so (`Sec-Fetch-Site: same-origin`), from any other that it is
/// another site's.
pub fn simulate(
    csrf: &CsrfPolicy,
    cors: &CorsHeadersConfig,
    request: &BrowserRequest,
    path: &str,
    host: &str,
) -> pingora::Result<Verdict> {
    let method = match request.method.trim() {
        "" => "GET".to_string(),
        method => method.to_ascii_uppercase(),
    };
    let mut req = RequestHeader::build(method.as_str(), path.as_bytes(), None)?;
    for (name, value) in &request.headers {
        req.append_header(name.clone(), value.as_str())?;
    }
    req.insert_header(ORIGIN, request.origin.as_str())?;
    let site = match same_host(&request.origin, host) {
        true => "same-origin",
        false => "cross-site",
    };
    req.insert_header("sec-fetch-site", site)?;
    if request.credentials {
        req.insert_header(COOKIE, "<the page's cookies>")?;
    }
    csrf.judge(&req, path, Some(host), cors)
}

/// Answers a request [`CsrfPolicy::refusal`] refuses, saying `why` and how
/// the app lets it through: 403 `permission_denied`, with the CORS policy's
/// headers so a page it allows can read it. The span records why, as the
/// policy's refusals are.
pub(crate) async fn refuse(
    session: &mut Session,
    span: Option<&EdgeSpan>,
    cors: &CorsHeadersConfig,
    why: &str,
) -> pingora::Result<()> {
    crate::close_if_body_unread(session);
    let message = format!(
        "{why}. To let it through, allow the origin in the gateway's cors, list it in \
         csrf.trusted_origins, or exempt the path in csrf.insecure_bypass_patterns"
    );
    respond_error(
        session,
        span,
        403,
        "permission_denied",
        &message,
        |req, resp| cors.apply(req, resp, span),
    )
    .await?;
    if let Some(span) = span {
        span.cors_refused(why.to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MetaHeaders;

    const HOST: &str = "api.example.com";

    /// Allows `https://app.example.com` without credentials and
    /// `https://creds.example.com` with them.
    fn cors() -> CorsHeadersConfig {
        cors::config(
            &pb::gateway::Cors {
                allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                    allowed_origins: vec!["https://app.example.com".into()],
                }),
                allowed_origins_with_credentials: Some(
                    pb::gateway::cors::AllowedOriginsWithCredentials::AllowedOrigins(
                        pb::gateway::CorsAllowedOrigins {
                            allowed_origins: vec!["https://creds.example.com".into()],
                        },
                    ),
                ),
                ..Default::default()
            },
            MetaHeaders::none(),
        )
        .unwrap()
    }

    fn policy(trusted: &[&str], bypass: &[&str]) -> CsrfPolicy {
        CsrfPolicy::from_proto(Some(&pb::gateway::Csrf {
            disabled: false,
            trusted_origins: trusted.iter().map(|o| o.to_string()).collect(),
            insecure_bypass_patterns: bypass.iter().map(|p| p.to_string()).collect(),
        }))
        .unwrap()
    }

    fn req(method: &str, path: &str, headers: &[(&'static str, &str)]) -> RequestHeader {
        let mut req = RequestHeader::build(method, path.as_bytes(), None).unwrap();
        for (name, value) in headers {
            req.insert_header(*name, *value).unwrap();
        }
        req
    }

    /// Why `policy` refuses `method` at `path` with `headers`, sent to
    /// [`HOST`] through a gateway with [`cors`].
    fn refusal(
        policy: &CsrfPolicy,
        method: &str,
        path: &str,
        headers: &[(&'static str, &str)],
    ) -> Option<String> {
        policy
            .refusal(&req(method, path, headers), path, Some(HOST), &cors())
            .unwrap()
    }

    const EVIL: (&str, &str) = ("origin", "https://evil.example");
    const CROSS: (&str, &str) = ("sec-fetch-site", "cross-site");

    #[test]
    fn a_browsers_unsafe_request_from_another_origin_is_refused() {
        let csrf = CsrfPolicy::default();
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            assert_eq!(
                refusal(&csrf, method, "/x", &[EVIL, CROSS]),
                Some(format!(
                    "cross-origin {method} from https://evil.example: origin not trusted, as the \
                     CORS policy does not allow it (origin not allowed), and path not exempt"
                ))
            );
        }
        // A sibling subdomain is another origin.
        let sibling = [
            ("origin", "https://blog.example.com"),
            ("sec-fetch-site", "same-site"),
        ];
        assert!(refusal(&csrf, "POST", "/x", &sibling).is_some());
        // One whose browser sends no Sec-Fetch-Site is judged by its Origin.
        assert!(refusal(&csrf, "POST", "/x", &[EVIL]).is_some());
        // Another origin that no Origin names is trusted by none.
        assert_eq!(
            refusal(&csrf, "POST", "/x", &[CROSS]).as_deref(),
            Some("cross-origin POST without an Origin, and path not exempt")
        );
    }

    #[test]
    fn what_no_page_of_another_origin_sent_passes() {
        let csrf = CsrfPolicy::default();
        for method in ["GET", "HEAD", "OPTIONS"] {
            assert_eq!(
                refusal(&csrf, method, "/x", &[EVIL, CROSS]),
                None,
                "{method}"
            );
        }
        for site in ["same-origin", "none"] {
            let headers = [EVIL, ("sec-fetch-site", site), ("cookie", "s=1")];
            assert_eq!(refusal(&csrf, "POST", "/x", &headers), None, "{site}");
        }
        // No browser: curl, a server, a webhook.
        assert_eq!(refusal(&csrf, "POST", "/x", &[("cookie", "s=1")]), None);
        // A browser older than Sec-Fetch-Site, on a page of the gateway's own
        // host, whatever its scheme and however it spells the port.
        for origin in [
            "https://api.example.com",
            "http://api.example.com",
            "https://api.example.com:443",
        ] {
            assert_eq!(
                refusal(&csrf, "POST", "/x", &[("origin", origin)]),
                None,
                "{origin}"
            );
        }
        assert_eq!(
            refusal(&CsrfPolicy::off(), "POST", "/x", &[EVIL, CROSS]),
            None
        );
    }

    #[test]
    fn an_origin_the_cors_policy_allows_for_what_it_sends_is_trusted() {
        let csrf = CsrfPolicy::default();
        let app = ("origin", "https://app.example.com");
        let creds = ("origin", "https://creds.example.com");
        let cookie = ("cookie", "session=1");
        assert_eq!(refusal(&csrf, "POST", "/x", &[app, CROSS]), None);
        assert_eq!(refusal(&csrf, "POST", "/x", &[creds, CROSS, cookie]), None);
        // Allowed only without credentials, it may not send them.
        assert_eq!(
            refusal(&csrf, "POST", "/x", &[app, CROSS, cookie]).as_deref(),
            Some(
                "cross-origin POST from https://app.example.com: origin not trusted, as the CORS \
                 policy does not allow it (origin not allowed with credentials, which the request \
                 carries (Authorization or Cookie)), and path not exempt"
            )
        );

        // With the gateway's CORS off, only what the check lists is trusted.
        let off = CorsHeadersConfig::off();
        let req = req("POST", "/x", &[app, CROSS]);
        assert_eq!(
            csrf.refusal(&req, "/x", Some(HOST), &off)
                .unwrap()
                .as_deref(),
            Some(
                "cross-origin POST from https://app.example.com: origin not trusted, as the \
                 gateway's CORS is off, and path not exempt"
            )
        );
        let trusting = policy(&["https://app.example.com"], &[]);
        assert_eq!(
            trusting.refusal(&req, "/x", Some(HOST), &off).unwrap(),
            None
        );
    }

    #[test]
    fn a_trusted_origin_may_send_with_credentials() {
        let csrf = policy(&["https://www.example.com"], &[]);
        let www = ("origin", "https://www.example.com");
        assert_eq!(
            refusal(&csrf, "POST", "/x", &[www, CROSS, ("cookie", "s=1")]),
            None
        );
        assert!(refusal(&csrf, "POST", "/x", &[EVIL, CROSS]).is_some());
    }

    #[test]
    fn an_exempt_path_passes_as_the_router_matches_it() {
        let csrf = policy(&[], &["/auth/saml/acs", "/payments/return/", "/sso/a b"]);
        let exempt = |path: &str| refusal(&csrf, "POST", path, &[EVIL, CROSS]).is_none();
        assert!(exempt("/auth/saml/acs"));
        // The router serves it with a trailing slash too.
        assert!(exempt("/auth/saml/acs/"));
        assert!(!exempt("/auth/saml/acs/more"));
        assert!(!exempt("/auth/saml"));
        // Every path under one ending in "/", and the path the router serves
        // as it.
        assert!(exempt("/payments/return/abc"));
        assert!(exempt("/payments/return/abc/def"));
        assert!(exempt("/payments/return"));
        assert!(!exempt("/payments/returns"));
        // Written decoded, matched decoded.
        assert!(exempt("/sso/a%20b"));
    }

    #[test]
    fn the_verdict_says_what_lets_a_request_through() {
        let csrf = policy(&["https://www.example.com"], &["/hook"]);
        let judge = |path: &str, headers: &[(&'static str, &str)]| {
            csrf.judge(&req("POST", path, headers), path, Some(HOST), &cors())
                .unwrap()
        };
        let www = ("origin", "https://www.example.com");
        let app = ("origin", "https://app.example.com");
        assert_eq!(judge("/x", &[www, CROSS]), Verdict::TrustedOrigin);
        assert_eq!(judge("/x", &[app, CROSS]), Verdict::AllowedByCors);
        assert_eq!(
            judge("/hook", &[EVIL, CROSS]),
            Verdict::Exempt("/hook".into())
        );
        assert!(matches!(judge("/x", &[EVIL, CROSS]), Verdict::Refused(_)));
        assert_eq!(
            judge("/x", &[]),
            Verdict::Unchecked("no browser sent it: it has no Origin".into())
        );
    }

    #[test]
    fn a_simulated_page_is_another_sites_unless_of_the_gateways_host() {
        let csrf = CsrfPolicy::default();
        let page = |origin: &str, method: &str, credentials: bool| BrowserRequest {
            origin: origin.into(),
            method: method.into(),
            headers: vec![("content-type".into(), "text/plain".into())],
            credentials,
            private_network: false,
        };
        let verdict = |page: BrowserRequest| simulate(&csrf, &cors(), &page, "/x", HOST).unwrap();
        assert!(matches!(
            verdict(page("https://evil.example", "post", false)),
            Verdict::Refused(_)
        ));
        assert_eq!(
            verdict(page("https://api.example.com", "POST", true)),
            Verdict::Unchecked("a page of the gateway's own origin sent it".into())
        );
        assert_eq!(
            verdict(page("https://app.example.com", "POST", false)),
            Verdict::AllowedByCors
        );
        // Its cookies are what the CORS policy does not let it send.
        assert!(matches!(
            verdict(page("https://app.example.com", "POST", true)),
            Verdict::Refused(_)
        ));
        assert_eq!(
            verdict(page("https://evil.example", "", false)),
            Verdict::Unchecked("GET is not checked".into())
        );
    }

    #[test]
    fn a_runtime_config_is_checked_as_a_config_file_is() {
        let from = |trusted: &str, bypass: &str| {
            CsrfPolicy::from_proto(Some(&pb::gateway::Csrf {
                disabled: false,
                trusted_origins: vec![trusted.to_string()],
                insecure_bypass_patterns: vec![bypass.to_string()],
            }))
            .map(|_| ())
            .map_err(|e| e.to_string())
        };
        assert_eq!(from("https://a.example", "/hook"), Ok(()));
        let err = from("https://a.example:443", "/hook").unwrap_err();
        assert!(
            err.starts_with("csrf.trusted_origins: \"https://a.example:443\""),
            "{err}"
        );
        let err = from("https://a.example", "POST /hook").unwrap_err();
        assert!(
            err.starts_with("csrf.insecure_bypass_patterns: \"POST /hook\""),
            "{err}"
        );

        let off = CsrfPolicy::from_proto(Some(&pb::gateway::Csrf {
            disabled: true,
            trusted_origins: vec!["not checked".into()],
            ..Default::default()
        }))
        .unwrap();
        assert!(!off.on);
        assert!(CsrfPolicy::from_proto(None).unwrap().on);
    }
}
