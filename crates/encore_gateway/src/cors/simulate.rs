//! What a browser makes of a gateway's CORS policy: a request a page would
//! send, run through the policy as the gateway answers it, with the checks
//! the browser makes of the answers itself, as the Fetch standard's CORS
//! check and CORS-preflight fetch do.
//!
//! A request the browser cannot send as it is, a "non-simple" one, is
//! preceded by a preflight: an `OPTIONS` request asking whether it may be.
//! One whose preflight is refused is never sent. A request sent with
//! credentials (`credentials: "include"`) carries the page's cookies, and
//! its answers must allow credentials, with the origin itself rather than
//! `*`.

use http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_REQUEST_HEADERS,
    ACCESS_CONTROL_REQUEST_METHOD, COOKIE, ORIGIN, VARY,
};
use pingora::http::{RequestHeader, ResponseHeader};

use super::cors_headers_config::CorsHeadersConfig;
use super::{explain, refusal};

/// The value a simulated request carries for its cookies.
const COOKIE_STAND_IN: &str = "<the page's cookies>";

/// A request a page sends to the gateway.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrowserRequest {
    /// The page's origin, as `https://app.example.com`.
    pub origin: String,
    /// Its method, `GET` unless given.
    pub method: String,
    /// The headers the page sets on it (name, value).
    pub headers: Vec<(String, String)>,
    /// Sent with credentials (`credentials: "include"`): with the page's
    /// cookies, its answers allowing them.
    pub credentials: bool,
    /// From a public page to a gateway on a private network (Private
    /// Network Access): its preflight asks for that.
    pub private_network: bool,
}

/// How the browser fares with a request ([`simulate`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Simulation {
    /// The gateway's CORS is off: it answers no preflight and adds no CORS
    /// header, so the service it sends the request to answers for CORS.
    pub off: bool,
    /// The preflight the browser sends first, when the request needs one.
    pub preflight: Option<Exchange>,
    /// The request itself; `None` when its preflight was refused, as it is
    /// then never sent.
    pub request: Option<Exchange>,
}

impl Simulation {
    /// Why the browser refuses the request, if it does: its preflight's
    /// refusal, else its own.
    pub fn refusal(&self) -> Option<&str> {
        self.preflight
            .iter()
            .chain(&self.request)
            .find_map(|exchange| exchange.refusal.as_deref())
    }

    /// Whether the page is given the response.
    pub fn allowed(&self) -> bool {
        !self.off && self.refusal().is_none()
    }
}

/// One request the browser sends and the gateway's answer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Exchange {
    pub method: String,
    /// The request's headers as the browser sends them (name, value).
    pub request_headers: Vec<(String, String)>,
    /// The CORS headers of the gateway's answer, `Vary` among them.
    pub response_headers: Vec<(String, String)>,
    /// Why the browser refuses the answer, if it does.
    pub refusal: Option<String>,
}

/// Whether the browser asks before sending `request`: one whose method,
/// headers or Private Network Access no simple request has.
pub fn needs_preflight(request: &BrowserRequest) -> bool {
    !matches!(method_of(request).as_str(), "GET" | "HEAD" | "POST")
        || !unsafe_header_names(&request.headers).is_empty()
        || request.private_network
}

/// `request`'s method, uppercase, `GET` unless given.
fn method_of(request: &BrowserRequest) -> String {
    match request.method.trim() {
        "" => "GET".to_string(),
        method => method.to_ascii_uppercase(),
    }
}

/// How the browser fares with `request` against `policy`: its preflight, if
/// it needs one, and then, unless the preflight is refused, the request.
pub fn simulate(policy: &CorsHeadersConfig, request: &BrowserRequest) -> Simulation {
    if !policy.is_on() {
        return Simulation {
            off: true,
            ..Default::default()
        };
    }
    let method = method_of(request);
    let unsafe_headers = unsafe_header_names(&request.headers);
    let needs_preflight = needs_preflight(request);

    let preflight = needs_preflight.then(|| {
        let mut headers = vec![
            (ORIGIN.to_string(), request.origin.clone()),
            (ACCESS_CONTROL_REQUEST_METHOD.to_string(), method.clone()),
        ];
        if !unsafe_headers.is_empty() {
            headers.push((
                ACCESS_CONTROL_REQUEST_HEADERS.to_string(),
                unsafe_headers.join(","),
            ));
        }
        if request.private_network {
            headers.push((
                "access-control-request-private-network".to_string(),
                "true".to_string(),
            ));
        }
        exchange(policy, "OPTIONS", headers, request.credentials)
    });
    if preflight.as_ref().is_some_and(|p| p.refusal.is_some()) {
        return Simulation {
            off: false,
            preflight,
            request: None,
        };
    }

    let mut headers = vec![(ORIGIN.to_string(), request.origin.clone())];
    headers.extend(
        request
            .headers
            .iter()
            .filter(|(name, _)| !name.trim().is_empty())
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.clone())),
    );
    if request.credentials {
        headers.push((COOKIE.to_string(), COOKIE_STAND_IN.to_string()));
    }
    let request = exchange(policy, &method, headers, request.credentials);
    Simulation {
        off: false,
        preflight,
        request: Some(request),
    }
}

/// `method` with `headers` sent to the gateway, and what the browser makes
/// of its answer, the request sent with credentials if `credentials`.
fn exchange(
    policy: &CorsHeadersConfig,
    method: &str,
    headers: Vec<(String, String)>,
    credentials: bool,
) -> Exchange {
    let built = RequestHeader::build(method, b"/", None).and_then(|mut req| {
        for (name, value) in &headers {
            req.append_header(name.clone(), value.as_str())?;
        }
        let mut resp = ResponseHeader::build(200, None)?;
        policy.set_headers(&req, &mut resp)?;
        Ok((req, resp))
    });
    let (req, resp) = match built {
        Ok(built) => built,
        Err(err) => {
            return Exchange {
                method: method.to_string(),
                request_headers: headers,
                response_headers: Vec::new(),
                refusal: Some(format!("the request could not be made: {err}")),
            };
        }
    };
    let refusal = refusal(&req, &resp)
        .map(|refusal| explain::reason(&refusal, &req))
        .or_else(|| credentials.then(|| credentials_refusal(&resp)).flatten());
    let response_headers = resp
        .headers
        .iter()
        .filter(|(name, _)| name.as_str().starts_with("access-control-") || *name == VARY)
        .map(|(name, value)| {
            (
                name.to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    Exchange {
        method: method.to_string(),
        request_headers: headers,
        response_headers,
        refusal,
    }
}

/// Why the browser refuses `resp` as the answer to a request sent with
/// credentials, beyond what any request needs: it must name the origin
/// rather than `*`, and allow credentials.
pub(crate) fn credentials_refusal(resp: &ResponseHeader) -> Option<String> {
    let header = |name| {
        resp.headers
            .get(name)
            .map(|v: &http::HeaderValue| v.as_bytes())
    };
    if header(ACCESS_CONTROL_ALLOW_ORIGIN) == Some(b"*") {
        return Some(
            "origin allowed only without credentials (Access-Control-Allow-Origin: *), \
             and the request is sent with them"
                .to_string(),
        );
    }
    if header(ACCESS_CONTROL_ALLOW_CREDENTIALS) != Some(b"true") {
        return Some(
            "credentials not allowed (no Access-Control-Allow-Credentials: true), \
             and the request is sent with them"
                .to_string(),
        );
    }
    None
}

/// The names of `headers` that are not CORS-safelisted, lowercase, sorted,
/// each once: those a preflight asks about, as the Fetch standard's
/// CORS-unsafe request-header names are. Every safelisted one is unsafe too
/// when their values come to more than 1024 bytes together.
fn unsafe_header_names(headers: &[(String, String)]) -> Vec<String> {
    let headers: Vec<(String, &str)> = headers
        .iter()
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim()))
        .filter(|(name, _)| !name.is_empty())
        .collect();
    let safelisted_size: usize = headers
        .iter()
        .filter(|(name, value)| safelisted(name, value))
        .map(|(_, value)| value.len())
        .sum();
    let mut names: Vec<String> = headers
        .into_iter()
        .filter(|(name, value)| safelisted_size > 1024 || !safelisted(name, value))
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Whether the request header `name` with `value` is CORS-safelisted: one a
/// page may send without a preflight, with a value of at most 128 bytes of
/// what its name allows.
fn safelisted(name: &str, value: &str) -> bool {
    if value.len() > 128 {
        return false;
    }
    let no_unsafe_byte = || !value.bytes().any(cors_unsafe_byte);
    match name {
        "accept" => no_unsafe_byte(),
        "accept-language" | "content-language" => value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" *,-.;=".contains(&b)),
        "content-type" => {
            let essence = value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            no_unsafe_byte()
                && matches!(
                    essence.as_str(),
                    "application/x-www-form-urlencoded" | "multipart/form-data" | "text/plain"
                )
        }
        "range" => simple_range(value),
        _ => false,
    }
}

/// A CORS-unsafe request-header byte: a control character but tab, or one
/// of `"():<>?@[\]{}` and DEL.
fn cors_unsafe_byte(b: u8) -> bool {
    (b < 0x20 && b != b'\t') || b == 0x7f || b"\"():<>?@[\\]{}".contains(&b)
}

/// Whether `value` is a simple range header value: one range of bytes with
/// a start, as `bytes=0-` or `bytes=0-499`.
fn simple_range(value: &str) -> bool {
    let Some(range) = value.strip_prefix("bytes=") else {
        return false;
    };
    let Some((start, end)) = range.split_once('-') else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(start) {
        return false;
    }
    end.is_empty() || (digits(end) && decimal_le(start, end))
}

/// Whether the decimal number `a` is at most `b`, both ASCII digits of any
/// length: as strings, so that no size overflows.
fn decimal_le(a: &str, b: &str) -> bool {
    fn trim(s: &str) -> &str {
        match s.trim_start_matches('0') {
            "" => "0",
            s => s,
        }
    }
    let (a, b) = (trim(a), trim(b));
    (a.len(), a) <= (b.len(), b)
}

#[cfg(test)]
mod tests {
    use encore_runtimecfg::pb;

    use super::*;
    use crate::cors::{MetaHeaders, config};

    /// `app.example.com` allowed with credentials, `public.example.com`
    /// without, and `x-tenant` besides the headers always allowed.
    fn policy(cfg: pb::gateway::Cors) -> CorsHeadersConfig {
        config(
            &pb::gateway::Cors {
                allowed_origins_with_credentials: pb::credentialed(["https://app.example.com"]),
                allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                    allowed_origins: vec!["https://public.example.com".to_string()],
                }),
                extra_allowed_headers: vec!["x-tenant".to_string()],
                ..cfg
            },
            MetaHeaders::none(),
        )
        .unwrap()
    }

    fn request(origin: &str, method: &str, headers: &[(&str, &str)]) -> BrowserRequest {
        BrowserRequest {
            origin: origin.to_string(),
            method: method.to_string(),
            headers: headers
                .iter()
                .map(|(n, v)| (n.to_string(), v.to_string()))
                .collect(),
            ..Default::default()
        }
    }

    fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
        headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// A simple request is sent without a preflight.
    #[test]
    fn a_simple_request_needs_no_preflight() {
        let sim = simulate(
            &policy(Default::default()),
            &request(
                "https://public.example.com",
                "post",
                &[
                    ("Content-Type", "text/plain;charset=utf-8"),
                    ("Accept", "*/*"),
                ],
            ),
        );
        assert!(sim.allowed(), "{sim:?}");
        assert_eq!(sim.preflight, None);
        let req = sim.request.unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(
            header(&req.response_headers, "access-control-allow-origin"),
            Some("https://public.example.com")
        );
    }

    /// A method or header that isn't simple, or a JSON body, takes a
    /// preflight asking for it; allowed, the request follows.
    #[test]
    fn a_request_that_is_not_simple_is_preflighted() {
        for (method, headers) in [
            ("PUT", vec![]),
            ("POST", vec![("content-type", "application/json")]),
            ("GET", vec![("X-Tenant", "acme")]),
        ] {
            let sim = simulate(
                &policy(Default::default()),
                &request("https://app.example.com", method, &headers),
            );
            assert!(sim.allowed(), "{method} {headers:?}: {sim:?}");
            let preflight = sim.preflight.as_ref().expect("a preflight");
            assert_eq!(preflight.method, "OPTIONS");
            assert_eq!(
                header(&preflight.request_headers, "access-control-request-method"),
                Some(method)
            );
            assert_eq!(
                sim.request.as_ref().map(|r| r.method.as_str()),
                Some(method)
            );
        }
        let sim = simulate(
            &policy(Default::default()),
            &request(
                "https://app.example.com",
                "GET",
                &[("X-Tenant", "a"), ("content-type", "application/json")],
            ),
        );
        assert_eq!(
            header(
                &sim.preflight.unwrap().request_headers,
                "access-control-request-headers"
            ),
            Some("content-type,x-tenant")
        );
    }

    /// A safelisted header is sent as it is only with a value a browser
    /// sends so: one range with a start, an Accept without unsafe bytes, a
    /// short value.
    #[test]
    fn a_safelisted_header_needs_a_safe_value() {
        let preflighted = |headers: &[(&str, &str)]| {
            simulate(
                &policy(Default::default()),
                &request("https://app.example.com", "GET", headers),
            )
            .preflight
            .is_some()
        };
        assert!(!preflighted(&[("range", "bytes=0-499")]));
        assert!(!preflighted(&[("range", "bytes=500-")]));
        // Offsets of any size, and leading zeros, compared as numbers.
        assert!(!preflighted(&[("range", "bytes=18446744073709551616-")]));
        assert!(!preflighted(&[(
            "range",
            "bytes=18446744073709551616-99999999999999999999999"
        )]));
        assert!(!preflighted(&[("range", "bytes=0010-10")]));
        assert!(!preflighted(&[(
            "accept",
            "application/json, text/*;q=0.8"
        )]));
        assert!(!preflighted(&[("accept-language", "en-US,en;q=0.9")]));
        for unsafe_value in [
            ("range", "bytes=0-1,5-9"),
            ("range", "bytes=-500"),
            ("range", "bytes=9-1"),
            (
                "range",
                "bytes=99999999999999999999999-18446744073709551616",
            ),
            ("accept", "text/html (x)"),
            ("accept-language", "en_US"),
            ("content-type", "text/plain; charset=\"utf-8\""),
        ] {
            assert!(preflighted(&[unsafe_value]), "{unsafe_value:?}");
        }
        let long = "a".repeat(129);
        assert!(preflighted(&[("accept", long.as_str())]));
        // Each short, but more than 1024 bytes together.
        let part = "a".repeat(100);
        let many: Vec<(&str, &str)> = (0..11).map(|_| ("accept", part.as_str())).collect();
        assert!(preflighted(&many));
    }

    /// A multi-range request is preflighted, and refused where `range` is
    /// not allowed: the request is never sent.
    #[test]
    fn a_multi_range_request_is_preflighted() {
        let sim = simulate(
            &policy(Default::default()),
            &request(
                "https://app.example.com",
                "GET",
                &[("Range", "bytes=0-1,5-9")],
            ),
        );
        assert_eq!(sim.refusal(), Some("headers range not allowed"));
        assert_eq!(sim.request, None);
    }

    /// A refused preflight says why, and the request is never sent.
    #[test]
    fn a_refused_preflight_stops_the_request() {
        let sim = simulate(
            &policy(Default::default()),
            &request("https://app.example.com", "GET", &[("x-secret", "1")]),
        );
        assert!(!sim.allowed());
        assert_eq!(sim.refusal(), Some("headers x-secret not allowed"));
        assert_eq!(sim.request, None);

        let mut private = request("https://app.example.com", "GET", &[]);
        private.private_network = true;
        let sim = simulate(&policy(Default::default()), &private);
        assert_eq!(sim.refusal(), Some("private network access not allowed"));
        let sim = simulate(
            &policy(pb::gateway::Cors {
                allow_private_network_access: true,
                ..Default::default()
            }),
            &private,
        );
        assert!(sim.allowed(), "{sim:?}");
    }

    /// With credentials, the origin must be allowed them, and the answer
    /// must allow them.
    #[test]
    fn credentials_need_an_origin_allowed_them() {
        let mut req = request("https://public.example.com", "GET", &[]);
        req.credentials = true;
        let sim = simulate(&policy(Default::default()), &req);
        assert_eq!(
            sim.refusal(),
            Some(
                "origin not allowed with credentials, which the request carries \
                 (Authorization or Cookie)"
            )
        );
        let sent = sim.request.unwrap();
        assert_eq!(
            header(&sent.request_headers, "cookie"),
            Some(COOKIE_STAND_IN)
        );

        req.origin = "https://app.example.com".to_string();
        let sim = simulate(&policy(Default::default()), &req);
        assert!(sim.allowed(), "{sim:?}");

        // Its preflight must allow them too.
        req.method = "DELETE".to_string();
        let sim = simulate(
            &policy(pb::gateway::Cors {
                disable_credentials: true,
                ..Default::default()
            }),
            &req,
        );
        assert_eq!(
            sim.refusal(),
            Some(
                "credentials not allowed (no Access-Control-Allow-Credentials: true), \
                 and the request is sent with them"
            )
        );
        assert_eq!(sim.request, None);
    }

    /// Every origin allowed without credentials is answered `*`, which a
    /// request with credentials can't take.
    #[test]
    fn star_is_no_answer_to_credentials() {
        let cors = config(&pb::gateway::Cors::default(), MetaHeaders::none()).unwrap();
        let mut req = request("https://anywhere.example", "GET", &[]);
        let sim = simulate(&cors, &req);
        assert!(sim.allowed(), "{sim:?}");
        req.credentials = true;
        // The gateway sees the cookie and refuses the origin outright.
        let sim = simulate(&cors, &req);
        assert!(!sim.allowed(), "{sim:?}");
    }

    /// With the gateway's CORS off, the service answers.
    #[test]
    fn cors_off_is_the_services() {
        let cors = config(
            &pb::gateway::Cors {
                disabled: true,
                ..Default::default()
            },
            MetaHeaders::none(),
        )
        .unwrap();
        let sim = simulate(&cors, &request("https://x.example", "PUT", &[]));
        assert!(sim.off);
        assert!(!sim.allowed());
        assert_eq!(sim.refusal(), None);
    }
}
