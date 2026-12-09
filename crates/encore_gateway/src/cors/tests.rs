use http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_REQUEST_HEADERS,
    ACCESS_CONTROL_REQUEST_METHOD, AUTHORIZATION, CONTENT_TYPE, ORIGIN,
};
use pingora::http::{RequestHeader, ResponseHeader};

use super::*;

fn check_origins(cors: &CorsHeadersConfig, creds: bool, good: bool, origins: &[HeaderValue]) {
    for origin in origins {
        let mut req = RequestHeader::build("OPTIONS", b"/", None).expect("construct request");
        req.insert_header(ORIGIN, origin)
            .expect("insert origin header");

        if creds {
            req.insert_header(ACCESS_CONTROL_REQUEST_HEADERS, AUTHORIZATION)
                .expect("insert access-control-request-headers");
        }

        let mut resp = ResponseHeader::build(200, None).expect("construct response");

        cors.apply(&req, &mut resp, None)
            .expect("apply cors config");

        // Answered with the origin, or with a literal `*` for any origin.
        let allow_origin = resp.headers.get(ACCESS_CONTROL_ALLOW_ORIGIN);
        let allowed = allow_origin.is_some_and(|val| val == origin || val == "*");

        if allowed != good {
            panic!("origin={origin:?} creds={creds}: got allowed={allowed}, want {good}");
        } else {
            println!("origin={origin:?} creds={creds}: ok allowed={allowed}");
        }
    }
}

fn check_headers(cors: &CorsHeadersConfig, allowed_headers: &[HeaderName], want_ok: bool) {
    let mut req = RequestHeader::build("OPTIONS", b"/", None).expect("construct request");

    req.insert_header(ORIGIN, HeaderValue::from_static("https://example.org"))
        .expect("insert origin header");

    req.insert_header(
        ACCESS_CONTROL_REQUEST_METHOD,
        HeaderValue::from_static("GET"),
    )
    .expect("insert access-control-request-method");

    let allowed_headers_val = HeaderValue::from_bytes(allowed_headers.join(", ").as_bytes())
        .expect("create access-control-request-headers value");
    req.insert_header(ACCESS_CONTROL_REQUEST_HEADERS, allowed_headers_val)
        .expect("insert access-control-request-headers");

    let mut resp = ResponseHeader::build(200, None).expect("construct response");

    cors.apply(&req, &mut resp, None)
        .expect("apply cors headers");

    if !allowed_headers.is_empty() && want_ok {
        // check that the CORS response is valid (e.g if its a request with credentials)
        assert!(
            resp.headers.get(ACCESS_CONTROL_ALLOW_ORIGIN).is_some(),
            "expected cors request to be valid, but access-control-allow-origin is not set"
        )
    }

    // check allowed headers.
    let allow_headers_val = resp
        .headers
        .get(ACCESS_CONTROL_ALLOW_HEADERS)
        .expect("access-control-allow-headers to be present")
        .to_str()
        .expect("convert to str");
    let allow_headers: HashSet<HeaderName> = allow_headers_val
        .split(",")
        .map(|val| HeaderName::from_bytes(val.trim().as_bytes()).expect("construct header name"))
        .collect();

    if want_ok {
        for val in allowed_headers {
            assert!(
                allow_headers.contains(val),
                "want header {val:?} to be allowed, got false; resp header={allow_headers_val}"
            )
        }
    } else {
        assert_ne!(
            allow_headers_val, "",
            "want headers not to be allowed, got {allow_headers_val}"
        );
    }
}

struct TestCase<'a> {
    cors_cfg: pb::gateway::Cors,
    creds_good_origins: &'a [HeaderValue],
    creds_bad_origins: &'a [HeaderValue],
    nocreds_good_origins: &'a [HeaderValue],
    nocreds_bad_origins: &'a [HeaderValue],
    good_headers: &'a [HeaderName],
    bad_headers: &'a [HeaderName],
}

fn run_test_case(test_case: TestCase) {
    let meta = MetaHeaders {
        allow_headers: [HeaderName::from_static("x-static-test")].into(),
        expose_headers: [HeaderName::from_static("x-exposed-test")].into(),
    };

    let cors = config(&test_case.cors_cfg, meta).expect("run cors config");

    check_origins(&cors, true, true, test_case.creds_good_origins);
    check_origins(&cors, true, false, test_case.creds_bad_origins);

    check_origins(&cors, false, true, test_case.nocreds_good_origins);
    check_origins(&cors, false, false, test_case.nocreds_bad_origins);

    check_headers(&cors, test_case.good_headers, true);

    for header in test_case.bad_headers {
        let mut test_headers = test_case.good_headers.to_vec();
        test_headers.push(header.clone());

        check_headers(&cors, &test_headers, false);
    }
}

#[test]
fn test_empty() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: None,
            allowed_origins_without_credentials: None,
            extra_allowed_headers: vec![],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[],
        creds_bad_origins: &[
            HeaderValue::from_static("foo.com"),
            HeaderValue::from_static("evil.com"),
            HeaderValue::from_static("localhost"),
        ],
        nocreds_good_origins: &[
            HeaderValue::from_static("foo.com"),
            HeaderValue::from_static("localhost"),
            HeaderValue::from_static(""),
            HeaderValue::from_static("icanhazcheezburger.com"),
        ],
        nocreds_bad_origins: &[],
        good_headers: &[CONTENT_TYPE, ORIGIN],
        bad_headers: &[
            HeaderName::from_static("x-requested-with"),
            HeaderName::from_static("x-forwarded-for"),
        ],
    });
}

#[test]
fn test_allowed_creds() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: pb::credentialed(vec![
                String::from("localhost"),
                String::from("ok.org"),
            ]),
            allowed_origins_without_credentials: None,
            extra_allowed_headers: vec![],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[
            HeaderValue::from_static("localhost"),
            HeaderValue::from_static("ok.org"),
        ],
        creds_bad_origins: &[
            HeaderValue::from_static("foo.com"),
            HeaderValue::from_static("evil.com"),
        ],
        nocreds_good_origins: &[
            HeaderValue::from_static("foo.com"),
            HeaderValue::from_static("localhost"),
            HeaderValue::from_static(""),
            HeaderValue::from_static("icanhazcheezburger.com"),
            HeaderValue::from_static("ok.org"),
        ],
        nocreds_bad_origins: &[],
        good_headers: &[],
        bad_headers: &[],
    });
}

#[test]
fn test_allowed_glob_creds() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: pb::credentialed(vec![
                String::from("https://*.example.com"),
                String::from("wss://ok1-*.example.com"),
                String::from("https://*-ok2.example.com"),
            ]),
            allowed_origins_without_credentials: None,
            extra_allowed_headers: vec![],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[
            HeaderValue::from_static("https://foo.example.com"),
            HeaderValue::from_static("wss://ok1-foo.example.com"),
            HeaderValue::from_static("https://foo-ok2.example.com"),
        ],
        creds_bad_origins: &[
            HeaderValue::from_static("http://foo.example.com"), // Wrong scheme
            HeaderValue::from_static("htts://.example.com"),    // No subdomain
            HeaderValue::from_static("ws://ok1-foo.example.com"), // Wrong scheme
            HeaderValue::from_static(".example.com"),           // No scheme
            HeaderValue::from_static("https://evil.com"),       // bad domain
        ],
        nocreds_good_origins: &[],
        nocreds_bad_origins: &[],
        good_headers: &[],
        bad_headers: &[],
    });
}

#[test]
fn test_allowed_nocreds() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: None,
            allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                allowed_origins: vec![String::from("localhost"), String::from("ok.org")],
            }),
            extra_allowed_headers: vec![],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[],
        creds_bad_origins: &[
            HeaderValue::from_static("localhost"),
            HeaderValue::from_static("ok.org"),
            HeaderValue::from_static("foo.com"),
            HeaderValue::from_static("evil.com"),
        ],
        nocreds_good_origins: &[
            HeaderValue::from_static("localhost"),
            HeaderValue::from_static("ok.org"),
        ],
        nocreds_bad_origins: &[
            HeaderValue::from_static("foo.com"),
            HeaderValue::from_static(""),
            HeaderValue::from_static("icanhazcheezburger.com"),
        ],
        good_headers: &[],
        bad_headers: &[],
    });
}

#[test]
fn test_allowed_disjoint_sets() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: pb::credentialed(vec![String::from("foo.com")]),
            allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                allowed_origins: vec![String::from("bar.org")],
            }),
            extra_allowed_headers: vec![],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[HeaderValue::from_static("foo.com")],
        creds_bad_origins: &[
            HeaderValue::from_static("bar.org"),
            HeaderValue::from_static(""),
            HeaderValue::from_static("localhost"),
        ],
        // An origin allowed credentials is allowed without them too: a
        // browser's preflight for a request with cookies carries none.
        nocreds_good_origins: &[
            HeaderValue::from_static("bar.org"),
            HeaderValue::from_static("foo.com"),
        ],
        nocreds_bad_origins: &[
            HeaderValue::from_static(""),
            HeaderValue::from_static("localhost"),
        ],
        good_headers: &[],
        bad_headers: &[],
    });
}

#[test]
fn test_allowed_wildcard_without_creds() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: None,
            allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                allowed_origins: vec![String::from("*")],
            }),
            extra_allowed_headers: vec![],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[],
        creds_bad_origins: &[
            HeaderValue::from_static("bar.org"),
            HeaderValue::from_static(""),
            HeaderValue::from_static("localhost"),
        ],
        nocreds_good_origins: &[
            HeaderValue::from_static("bar.org"),
            HeaderValue::from_static("bar.com"),
            HeaderValue::from_static(""),
            HeaderValue::from_static("localhost"),
        ],
        nocreds_bad_origins: &[],
        good_headers: &[],
        bad_headers: &[],
    });
}

/// There is no allowing every origin with credentials: a `*` among the
/// credentialed origins allows none (gateway ADR 0006).
#[test]
fn test_wildcard_with_creds_allows_no_origin() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: pb::credentialed(vec![
                "*".to_string(),
                "ok.org".to_string(),
            ]),
            allowed_origins_without_credentials: None,
            extra_allowed_headers: vec![],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[HeaderValue::from_static("ok.org")],
        creds_bad_origins: &[
            HeaderValue::from_static("bar.org"),
            HeaderValue::from_static(""),
            HeaderValue::from_static("unsafe.evil.com"),
        ],
        nocreds_good_origins: &[],
        nocreds_bad_origins: &[],
        good_headers: &[],
        bad_headers: &[],
    });
}

#[test]
fn test_extra_headers() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: None,
            allowed_origins_without_credentials: None,
            extra_allowed_headers: vec![
                "Not-Authorization".to_string(),
                "X-Forwarded-For".to_string(),
                "X-Real-Ip".to_string(),
            ],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[],
        creds_bad_origins: &[],
        nocreds_good_origins: &[],
        nocreds_bad_origins: &[],
        good_headers: &[
            CONTENT_TYPE,
            ORIGIN,
            HeaderName::from_static("x-requested-with"),
            HeaderName::from_static("x-real-ip"),
            HeaderName::from_static("not-authorization"),
        ],
        bad_headers: &[
            HeaderName::from_static("x-forwarded-for"),
            HeaderName::from_static("x-evil-header"),
            HeaderName::from_static("authorization"),
        ],
    });
}

#[test]
fn test_extra_headers_wildcard() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: None,
            allowed_origins_without_credentials: None,
            extra_allowed_headers: vec![
                "X-Forwarded-For".to_string(),
                "*".to_string(),
                "X-Real-Ip".to_string(),
            ],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[],
        creds_bad_origins: &[],
        nocreds_good_origins: &[],
        nocreds_bad_origins: &[],
        good_headers: &[
            CONTENT_TYPE,
            ORIGIN,
            HeaderName::from_static("x-requested-with"),
            HeaderName::from_static("x-real-ip"),
            HeaderName::from_static("x-forwarded-for"),
            HeaderName::from_static("x-evil-header"),
            HeaderName::from_static("not-authorization"),
        ],
        bad_headers: &[HeaderName::from_static("authorization")],
    });
}

#[test]
fn test_static_headers() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: None,
            allowed_origins_without_credentials: None,
            extra_allowed_headers: vec![],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[],
        creds_bad_origins: &[],
        nocreds_good_origins: &[],
        nocreds_bad_origins: &[],
        good_headers: &[
            CONTENT_TYPE,
            ORIGIN,
            HeaderName::from_static("x-static-test"),
        ],
        bad_headers: &[],
    });
}

#[test]
fn test_wildcard_without_creds() {
    run_test_case(TestCase {
        cors_cfg: pb::gateway::Cors {
            disabled: false,
            debug: false,
            disable_credentials: false,
            allowed_origins_with_credentials: pb::credentialed(vec![String::from(
                "https://vercel.app",
            )]),
            allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
                allowed_origins: vec![String::from("https://*-foo.vercel.app")],
            }),
            extra_allowed_headers: vec![],
            extra_exposed_headers: vec![],
            allow_private_network_access: false,
        },
        creds_good_origins: &[],
        creds_bad_origins: &[HeaderValue::from_static("https://blah-foo.vercel.app")],
        nocreds_good_origins: &[HeaderValue::from_static("https://blah-foo.vercel.app")],
        nocreds_bad_origins: &[],
        good_headers: &[],
        bad_headers: &[],
    });
}

/// A preflight from an allowed origin for `method`, with `headers` (name,
/// value) added, against a response with `ACAO` and `grants`.
fn preflight_allowed(method: &str, headers: &[(&str, &str)], grants: &[(&str, &str)]) -> bool {
    let mut req = RequestHeader::build("OPTIONS", b"/", None).unwrap();
    req.insert_header(ORIGIN, "https://app.example.com")
        .unwrap();
    req.insert_header(ACCESS_CONTROL_REQUEST_METHOD, method)
        .unwrap();
    for (name, value) in headers {
        req.append_header(name.to_string(), *value).unwrap();
    }
    let mut resp = ResponseHeader::build(200, None).unwrap();
    resp.insert_header(ACCESS_CONTROL_ALLOW_ORIGIN, "https://app.example.com")
        .unwrap();
    for (name, value) in grants {
        resp.append_header(name.to_string(), *value).unwrap();
    }
    allowed(&req, &resp)
}

#[test]
fn a_preflight_needs_its_method_granted() {
    const ACAM: &str = "access-control-allow-methods";
    const ACAC: &str = "access-control-allow-credentials";
    assert!(!preflight_allowed("PUT", &[], &[]));
    assert!(!preflight_allowed("PUT", &[], &[(ACAM, "GET, POST")]));
    assert!(preflight_allowed("PUT", &[], &[(ACAM, "GET, PUT")]));
    assert!(preflight_allowed("PUT", &[], &[(ACAM, "*")]));
    // `*` is no wildcard for a request with credentials.
    assert!(!preflight_allowed(
        "PUT",
        &[],
        &[(ACAM, "*"), (ACAC, "true")]
    ));
    // CORS-safelisted methods need no grant.
    assert!(preflight_allowed("GET", &[], &[]));
    assert!(preflight_allowed("POST", &[], &[(ACAM, "PUT")]));
}

#[test]
fn a_preflight_needs_every_header_granted() {
    const ACRH: &str = "access-control-request-headers";
    const ACAH: &str = "access-control-allow-headers";
    const ACAC: &str = "access-control-allow-credentials";
    let req = [(ACRH, "x-custom, Content-Type")];
    assert!(!preflight_allowed("GET", &req, &[]));
    assert!(!preflight_allowed("GET", &req, &[(ACAH, "content-type")]));
    assert!(preflight_allowed(
        "GET",
        &req,
        &[(ACAH, "Content-Type, X-Custom")]
    ));
    assert!(preflight_allowed(
        "GET",
        &req,
        &[(ACAH, "content-type"), (ACAH, "x-custom")]
    ));
    assert!(preflight_allowed("GET", &req, &[(ACAH, "*")]));
    assert!(!preflight_allowed(
        "GET",
        &req,
        &[(ACAH, "*"), (ACAC, "true")]
    ));
    // `*` does not cover `authorization`.
    let auth = [(ACRH, "authorization")];
    assert!(!preflight_allowed("GET", &auth, &[(ACAH, "*")]));
    assert!(preflight_allowed(
        "GET",
        &auth,
        &[(ACAH, "*, Authorization")]
    ));
}

#[test]
fn a_preflight_needs_private_network_access_granted() {
    const ACRPN: &str = "access-control-request-private-network";
    const ACAPN: &str = "access-control-allow-private-network";
    let req = [(ACRPN, "true")];
    assert!(!preflight_allowed("GET", &req, &[]));
    assert!(!preflight_allowed("GET", &req, &[(ACAPN, "false")]));
    assert!(preflight_allowed("GET", &req, &[(ACAPN, "true")]));
}

#[test]
fn a_cors_request_needs_only_its_origin_granted() {
    let mut req = RequestHeader::build("PUT", b"/", None).unwrap();
    req.insert_header(ORIGIN, "https://app.example.com")
        .unwrap();
    req.insert_header(ACCESS_CONTROL_REQUEST_HEADERS, "x-custom")
        .unwrap();
    let mut resp = ResponseHeader::build(200, None).unwrap();
    assert!(!allowed(&req, &resp));
    resp.insert_header(ACCESS_CONTROL_ALLOW_ORIGIN, "https://app.example.com")
        .unwrap();
    assert!(allowed(&req, &resp));
    let no_origin = RequestHeader::build("OPTIONS", b"/", None).unwrap();
    assert!(allowed(
        &no_origin,
        &ResponseHeader::build(200, None).unwrap()
    ));
}

/// A response says credentials are allowed only to an origin allowed them:
/// one allowed only without them gets the origin echoed, and no
/// `Access-Control-Allow-Credentials`, so a browser neither sends cookies its
/// preflight didn't mention nor lets the page read a credentialed response.
#[test]
// Builds v1's "every origin, with credentials", to see it refused.
#[allow(deprecated)]
fn credentials_are_allowed_only_to_origins_allowed_them() {
    use http::header::ACCESS_CONTROL_ALLOW_CREDENTIALS;
    let allows_credentials = |cfg: &pb::gateway::Cors, origin: &'static str, creds: bool| {
        let cors = config(cfg, MetaHeaders::none()).expect("cors config");
        let mut req = RequestHeader::build("OPTIONS", b"/", None).expect("request");
        req.insert_header(ORIGIN, HeaderValue::from_static(origin))
            .expect("origin");
        req.insert_header(
            ACCESS_CONTROL_REQUEST_METHOD,
            HeaderValue::from_static("POST"),
        )
        .expect("request method");
        if creds {
            req.insert_header(ACCESS_CONTROL_REQUEST_HEADERS, AUTHORIZATION)
                .expect("request headers");
        }
        let mut resp = ResponseHeader::build(200, None).expect("response");
        cors.apply(&req, &mut resp, None).expect("apply");
        (
            resp.headers.get(ACCESS_CONTROL_ALLOW_ORIGIN).is_some(),
            resp.headers.get(ACCESS_CONTROL_ALLOW_CREDENTIALS).is_some(),
        )
    };

    // No config: any origin, never with credentials.
    let default = pb::gateway::Cors::default();
    assert_eq!(
        allows_credentials(&default, "https://evil.example", false),
        (true, false)
    );
    assert_eq!(
        allows_credentials(&default, "https://evil.example", true),
        (false, false)
    );

    let listed = pb::gateway::Cors {
        allowed_origins_with_credentials: pb::credentialed(["https://app.example"]),
        ..Default::default()
    };
    assert_eq!(
        allows_credentials(&listed, "https://app.example", true),
        (true, true)
    );
    assert_eq!(
        allows_credentials(&listed, "https://app.example", false),
        (true, true)
    );
    assert_eq!(
        allows_credentials(&listed, "https://evil.example", false),
        (true, false)
    );
    assert_eq!(
        allows_credentials(&listed, "https://evil.example", true),
        (false, false)
    );

    // v1's "every origin, with credentials", which the shared message still
    // carries, allows none (gateway ADR 0006).
    let unsafe_all = pb::gateway::Cors {
        allowed_origins_with_credentials: Some(
            pb::gateway::cors::AllowedOriginsWithCredentials::UnsafeAllowAllOriginsWithCredentials(
                true,
            ),
        ),
        ..Default::default()
    };
    assert_eq!(
        allows_credentials(&unsafe_all, "https://evil.example", true),
        (false, false)
    );
}

/// What `cfg` answers `method` from `origin`, with credentials if `creds`,
/// given the response `upstream` (name, value) headers: the response's
/// headers after the policy is applied.
fn answer(
    cfg: &pb::gateway::Cors,
    method: &str,
    origin: &'static str,
    creds: bool,
    upstream: &[(&'static str, &'static str)],
) -> http::HeaderMap {
    let cors = config(cfg, MetaHeaders::none()).expect("cors config");
    let mut req = RequestHeader::build(method, b"/", None).expect("request");
    req.insert_header(ORIGIN, origin).expect("origin");
    if creds {
        req.insert_header(http::header::COOKIE, "session=1")
            .expect("cookie");
    }
    let mut resp = ResponseHeader::build(200, None).expect("response");
    for (name, value) in upstream {
        resp.append_header(*name, *value).expect("upstream header");
    }
    cors.apply(&req, &mut resp, None).expect("apply");
    resp.headers.clone()
}

/// Every origin allowed without credentials is answered with a literal `*`,
/// which a browser refuses for a credentialed request; an origin allowed
/// credentials is answered with itself, as a pattern's match is.
#[test]
fn star_is_answered_as_star() {
    use http::header::{ACCESS_CONTROL_ALLOW_CREDENTIALS, VARY};
    let cfg = pb::gateway::Cors {
        allowed_origins_with_credentials: pb::credentialed(["https://app.example.com"]),
        ..Default::default()
    };
    let headers = answer(&cfg, "GET", "https://evil.example", false, &[]);
    assert_eq!(headers[ACCESS_CONTROL_ALLOW_ORIGIN], "*");
    assert!(!headers.contains_key(ACCESS_CONTROL_ALLOW_CREDENTIALS));
    // With credentials, not allowed at all.
    let headers = answer(&cfg, "GET", "https://evil.example", true, &[]);
    assert!(!headers.contains_key(ACCESS_CONTROL_ALLOW_ORIGIN));
    // Listed with credentials: the origin, and credentials allowed, with or
    // without them; the answer depends on the origin, as `Vary` says.
    for creds in [false, true] {
        let headers = answer(&cfg, "GET", "https://app.example.com", creds, &[]);
        assert_eq!(
            headers[ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://app.example.com"
        );
        assert_eq!(headers[ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");
        assert!(headers[VARY].to_str().unwrap().contains("origin"));
    }

    // A pattern is answered with the origin it matched.
    let patterns = pb::gateway::Cors {
        allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
            allowed_origins: vec!["https://*.example.com".into()],
        }),
        allowed_origins_with_credentials: pb::credentialed(["https://*.app.example"]),
        ..Default::default()
    };
    let headers = answer(&patterns, "GET", "https://shop.example.com", false, &[]);
    assert_eq!(
        headers[ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://shop.example.com"
    );
    let headers = answer(&patterns, "GET", "https://pr-1.app.example", true, &[]);
    assert_eq!(
        headers[ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://pr-1.app.example"
    );
    assert_eq!(headers[ACCESS_CONTROL_ALLOW_CREDENTIALS], "true");
    let headers = answer(&patterns, "GET", "https://evil.example", false, &[]);
    assert!(!headers.contains_key(ACCESS_CONTROL_ALLOW_ORIGIN));
}

/// The gateway's CORS headers replace the service's: one
/// `Access-Control-Allow-Origin`, the policy's, or none, whatever the service
/// sent. The service's `Vary` is kept, with the policy's added.
#[test]
fn the_gateways_headers_replace_the_services() {
    use http::header::{
        ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE,
        VARY,
    };
    let cfg = pb::gateway::Cors {
        allowed_origins_with_credentials: pb::credentialed(["https://app.example.com"]),
        ..Default::default()
    };
    let services = [
        ("access-control-allow-origin", "*"),
        ("Access-Control-Allow-Credentials", "true"),
        ("access-control-expose-headers", "x-secret"),
        ("access-control-max-age", "600"),
        ("vary", "Accept-Encoding"),
        ("vary", "Origin"),
    ];
    let headers = answer(&cfg, "GET", "https://app.example.com", true, &services);
    let origins: Vec<_> = headers
        .get_all(ACCESS_CONTROL_ALLOW_ORIGIN)
        .iter()
        .collect();
    assert_eq!(origins, ["https://app.example.com"]);
    assert_eq!(
        headers
            .get_all(ACCESS_CONTROL_ALLOW_CREDENTIALS)
            .iter()
            .count(),
        1
    );
    assert!(
        !headers[ACCESS_CONTROL_EXPOSE_HEADERS]
            .to_str()
            .unwrap()
            .contains("x-secret")
    );
    assert!(!headers.contains_key(ACCESS_CONTROL_MAX_AGE));
    let vary: Vec<_> = headers.get_all(VARY).iter().collect();
    assert_eq!(
        vary,
        ["Accept-Encoding, Origin, access-control-request-method, access-control-request-headers"]
    );

    // An origin the policy refuses gets none, though the service allowed it.
    let headers = answer(&cfg, "GET", "https://evil.example", true, &services);
    assert!(!headers.contains_key(ACCESS_CONTROL_ALLOW_ORIGIN));
    assert!(!headers.contains_key(ACCESS_CONTROL_ALLOW_CREDENTIALS));

    // `Vary: *` already says everything.
    let headers = answer(&cfg, "GET", "https://evil.example", false, &[("vary", "*")]);
    assert_eq!(headers[VARY], "*");
}

/// With CORS off, the policy adds nothing and takes nothing away: the
/// service's headers are the answer, a preflight's included.
#[test]
fn cors_off_leaves_the_services_headers() {
    let cfg = pb::gateway::Cors {
        disabled: true,
        // Ignored.
        allowed_origins_with_credentials: pb::credentialed(["https://app.example.com"]),
        ..Default::default()
    };
    assert!(!config(&cfg, MetaHeaders::none()).unwrap().is_on());
    let services = [
        ("access-control-allow-origin", "https://mine.example"),
        ("vary", "Origin"),
    ];
    for method in ["GET", "OPTIONS"] {
        for (origin, creds) in [
            ("https://app.example.com", true),
            ("https://x.example", false),
        ] {
            let headers = answer(&cfg, method, origin, creds, &services);
            assert_eq!(headers.len(), 2, "{headers:?}");
            assert_eq!(headers[ACCESS_CONTROL_ALLOW_ORIGIN], "https://mine.example");
            assert_eq!(headers[http::header::VARY], "Origin");
        }
        assert!(answer(&cfg, method, "https://x.example", false, &[]).is_empty());
    }
}

/// What a browser refuses about a preflight from an allowed origin for
/// `method`, with `headers` (name, value) added, against a response with
/// `ACAO` and `grants`.
fn preflight_refusal(
    method: &str,
    headers: &[(&str, &str)],
    grants: &[(&str, &str)],
) -> Option<Refusal> {
    let mut req = RequestHeader::build("OPTIONS", b"/", None).unwrap();
    req.insert_header(ORIGIN, "https://app.example.com")
        .unwrap();
    req.insert_header(ACCESS_CONTROL_REQUEST_METHOD, method)
        .unwrap();
    for (name, value) in headers {
        req.append_header(name.to_string(), *value).unwrap();
    }
    let mut resp = ResponseHeader::build(200, None).unwrap();
    resp.insert_header(ACCESS_CONTROL_ALLOW_ORIGIN, "https://app.example.com")
        .unwrap();
    for (name, value) in grants {
        resp.append_header(name.to_string(), *value).unwrap();
    }
    refusal(&req, &resp)
}

/// A refusal names what was refused: the method, the headers not granted,
/// private network access; an answer without `Access-Control-Allow-Origin`
/// refuses the origin, a preflight's or not.
#[test]
fn a_refusal_says_what_was_refused() {
    assert_eq!(
        preflight_refusal("PUT", &[], &[("access-control-allow-methods", "GET")]),
        Some(Refusal::Method("PUT".to_string()))
    );
    assert_eq!(
        preflight_refusal(
            "GET",
            &[("access-control-request-headers", "x-a, content-type, x-b")],
            &[("access-control-allow-headers", "content-type")],
        ),
        Some(Refusal::Headers(vec!["x-a".to_string(), "x-b".to_string()]))
    );
    assert_eq!(
        preflight_refusal(
            "GET",
            &[("access-control-request-private-network", "true")],
            &[],
        ),
        Some(Refusal::PrivateNetwork)
    );
    assert_eq!(preflight_refusal("GET", &[], &[]), None);

    for method in ["OPTIONS", "GET"] {
        let mut req = RequestHeader::build(method, b"/", None).unwrap();
        req.insert_header(ORIGIN, "https://app.example.com")
            .unwrap();
        req.insert_header(ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .unwrap();
        let resp = ResponseHeader::build(200, None).unwrap();
        assert_eq!(refusal(&req, &resp), Some(Refusal::Origin), "{method}");
    }
}

/// The lines logged while it is installed: each one's level, its fields,
/// `name=value`, and the span current in the OTel context as it was logged,
/// the one a log record is exported under.
#[derive(Clone, Default)]
struct Lines(std::sync::Arc<std::sync::Mutex<Vec<Line>>>);

#[derive(Clone, Debug)]
struct Line {
    level: tracing::Level,
    target: String,
    fields: String,
    span: opentelemetry::trace::SpanId,
}

impl Lines {
    fn take(&self) -> Vec<Line> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Lines {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        use opentelemetry::trace::TraceContextExt;
        use std::fmt::Write;

        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                let _ = write!(self.0, " {}={value}", field.name());
            }
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = write!(self.0, " {}={value:?}", field.name());
            }
        }
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        let span = opentelemetry::Context::current()
            .span()
            .span_context()
            .span_id();
        self.0.lock().unwrap().push(Line {
            level: *event.metadata().level(),
            target: event.metadata().target().to_string(),
            fields: fields.0,
            span,
        });
    }
}

use encore_telemetry::opentelemetry;

/// A policy allowing `https://app.example.com` with credentials and
/// `https://public.example.com` without.
fn explained_policy() -> CorsHeadersConfig {
    let cfg = pb::gateway::Cors {
        allowed_origins_with_credentials: pb::credentialed(["https://app.example.com"]),
        allowed_origins_without_credentials: Some(CorsAllowedOrigins {
            allowed_origins: vec!["https://public.example.com".to_string()],
        }),
        ..Default::default()
    };
    config(&cfg, MetaHeaders::none()).unwrap()
}

/// What answering `method` from `origin` with `headers`, given the service's
/// `theirs`, logs at `encore_gateway::cors` up to `level`, and records as
/// the request's `encore.cors.refusal`. Each line is logged in the context
/// of the request's span.
fn explained(
    level: tracing::Level,
    method: &str,
    origin: Option<&str>,
    headers: &[(&str, &str)],
    theirs: &[(&'static str, &'static str)],
) -> (Vec<Line>, Option<String>) {
    use tracing_subscriber::Layer;
    use tracing_subscriber::layer::SubscriberExt;

    let cors = explained_policy();
    let (tracer, recorded) = crate::edge::testing::tracer(1.0);
    let mut req = RequestHeader::build(method, b"/", None).unwrap();
    if let Some(origin) = origin {
        req.insert_header(ORIGIN, origin).unwrap();
    }
    for (name, value) in headers {
        req.append_header(name.to_string(), *value).unwrap();
    }
    let mut resp = ResponseHeader::build(200, None).unwrap();
    for (name, value) in theirs {
        resp.append_header(*name, *value).unwrap();
    }
    let span = tracer.start(
        &req,
        None,
        std::time::SystemTime::now(),
        None,
        Some("api"),
        None,
        crate::edge::Capture::Exchange,
        None,
    );
    let span_id = span.span_context().span_id();
    let lines = Lines::default();
    let filter = tracing_subscriber::filter::Targets::new().with_target("encore_gateway", level);
    let subscriber = tracing_subscriber::registry().with(lines.clone().with_filter(filter));
    tracing::subscriber::with_default(subscriber, || {
        cors.apply(&req, &mut resp, Some(&span)).unwrap();
    });
    span.end(200, None);

    let lines = lines.take();
    for line in &lines {
        assert_eq!(line.target, "encore_gateway::cors", "{line:?}");
        assert_eq!(line.span, span_id, "{line:?}");
    }
    let spans = recorded.spans();
    let [recorded] = spans.as_slice() else {
        panic!("{spans:?}")
    };
    let refusal =
        encore_telemetry::testing::str_attr(recorded, "encore.cors.refusal").map(str::to_string);
    (lines, refusal)
}

/// The one line of `lines`, at `level`.
fn one_line(lines: &[Line], level: tracing::Level) -> &str {
    let [line] = lines else {
        panic!("not one line: {lines:?}")
    };
    assert_eq!(line.level, level, "{line:?}");
    &line.fields
}

/// An answer the browser refuses is recorded on the request's span, saying
/// why, and logged at `debug`, in the span's context, under
/// `encore_gateway::cors`.
#[test]
fn a_refusal_is_recorded_on_the_span_and_logged_at_debug() {
    use tracing::Level;

    let (lines, refusal) = explained(
        Level::DEBUG,
        "OPTIONS",
        Some("https://app.example.com"),
        &[
            ("access-control-request-method", "GET"),
            ("access-control-request-headers", "content-type, x-secret"),
        ],
        &[],
    );
    assert_eq!(refusal.as_deref(), Some("headers x-secret not allowed"));
    let line = one_line(&lines, Level::DEBUG);
    for want in [
        "message=CORS preflight from https://app.example.com refused: headers x-secret not allowed",
        "requested_method=GET",
        "requested_headers=content-type, x-secret",
        "access-control-allow-origin: https://app.example.com",
    ] {
        assert!(line.contains(want), "{want:?} in {line}");
    }

    let (_, refusal) = explained(
        Level::DEBUG,
        "OPTIONS",
        Some("https://app.example.com"),
        &[
            ("access-control-request-method", "GET"),
            ("access-control-request-private-network", "true"),
        ],
        &[],
    );
    assert_eq!(
        refusal.as_deref(),
        Some("private network access not allowed")
    );

    let (lines, refusal) = explained(
        Level::DEBUG,
        "OPTIONS",
        Some("https://evil.example"),
        &[("access-control-request-method", "GET")],
        &[],
    );
    assert_eq!(refusal.as_deref(), Some("origin not allowed"));
    assert!(
        one_line(&lines, Level::DEBUG)
            .contains("CORS preflight from https://evil.example refused: origin not allowed"),
        "{lines:?}"
    );

    // A request the gateway sends on all the same: allowed without
    // credentials, but sent with them.
    let (lines, refusal) = explained(
        Level::DEBUG,
        "GET",
        Some("https://public.example.com"),
        &[("cookie", "session=1")],
        &[],
    );
    let why = "origin not allowed with credentials, which the request carries \
               (Authorization or Cookie)";
    assert_eq!(refusal.as_deref(), Some(why));
    let line = one_line(&lines, Level::DEBUG);
    assert!(
        line.contains(&format!(
            "CORS request from https://public.example.com refused: {why}"
        )),
        "{line}"
    );
    assert!(line.contains("credentials=true"), "{line}");
    assert!(!line.contains("requested_method="), "{line}");
}

/// A refusal logged at `debug` names the service's CORS headers it replaced
/// too.
#[test]
fn a_refusal_at_debug_names_the_headers_it_replaced() {
    use tracing::Level;

    let (lines, refusal) = explained(
        Level::DEBUG,
        "GET",
        Some("https://evil.example"),
        &[("cookie", "session=1")],
        &[("access-control-allow-origin", "*")],
    );
    assert_eq!(
        refusal.as_deref(),
        Some(
            "origin not allowed with credentials, which the request carries (Authorization or Cookie)"
        )
    );
    let line = one_line(&lines, Level::DEBUG);
    assert!(
        line.contains("replaced=access-control-allow-origin: *"),
        "{line}"
    );
}

/// An answer the browser takes is logged at `trace` only, and records
/// nothing on the span; so is a request without `Origin`.
#[test]
fn every_answer_is_logged_at_trace() {
    use tracing::Level;

    let preflight = [
        ("access-control-request-method", "PUT"),
        ("access-control-request-headers", "content-type"),
    ];
    let (lines, refusal) = explained(
        Level::DEBUG,
        "OPTIONS",
        Some("https://app.example.com"),
        &preflight,
        &[],
    );
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(refusal, None);

    let (lines, refusal) = explained(
        Level::TRACE,
        "OPTIONS",
        Some("https://app.example.com"),
        &preflight,
        &[],
    );
    assert_eq!(refusal, None);
    let line = one_line(&lines, Level::TRACE);
    for want in [
        "message=CORS preflight from https://app.example.com allowed",
        "requested_method=PUT",
        "requested_headers=content-type",
        "access-control-allow-origin: https://app.example.com",
        "access-control-allow-credentials: true",
        "access-control-allow-methods: PUT",
    ] {
        assert!(line.contains(want), "{want:?} in {line}");
    }
    assert!(!line.contains("replaced="), "{line}");

    let (lines, _) = explained(
        Level::TRACE,
        "GET",
        Some("https://public.example.com"),
        &[],
        &[("access-control-allow-origin", "https://mine.example")],
    );
    let line = one_line(&lines, Level::TRACE);
    for want in [
        "message=CORS request from https://public.example.com allowed",
        "access-control-allow-origin: https://public.example.com",
        "access-control-expose-headers: x-request-id",
        "replaced=access-control-allow-origin: https://mine.example",
    ] {
        assert!(line.contains(want), "{want:?} in {line}");
    }

    let (lines, refusal) = explained(Level::TRACE, "GET", None, &[], &[]);
    assert_eq!(refusal, None);
    assert!(
        one_line(&lines, Level::TRACE)
            .contains("CORS request without Origin: not a cross-origin request"),
        "{lines:?}"
    );
}

/// With the gateway's lines at `info`, as they are unless asked, nothing is
/// logged, but a refusal is recorded all the same.
#[test]
fn a_refusal_is_recorded_without_logging() {
    let (lines, refusal) = explained(
        tracing::Level::INFO,
        "OPTIONS",
        Some("https://evil.example"),
        &[("access-control-request-method", "GET")],
        &[],
    );
    assert!(lines.is_empty(), "{lines:?}");
    assert_eq!(refusal.as_deref(), Some("origin not allowed"));
}
