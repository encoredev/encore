//! Public requests for a gateway another container serves: relayed there as
//! they came, signed for that gateway, and served there as the client's.

use super::*;

/// A public request another container's gateway relayed here, for
/// `gateway`, signed with key `id`, from `client`, sent to `host`.
fn relayed(id: u32, key: &str, gateway: &str, target: &str, host: &str, client: &str) -> String {
    let headers = relay_headers(id, key, gateway, host, client);
    format!("{target} HTTP/1.1\r\nhost: container-a:8080\r\n{headers}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_request_for_a_gateway_elsewhere_is_relayed_there_signed() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        "POST /reports?year=2026 HTTP/1.1\r\nhost: admin.example.com\r\ncontent-length: 0\r\n\
         x-encore-meta-caller: api:admin.Purge\r\nx-encore-client-ip: 198.51.100.1\r\n\
         traceparent: 00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-00\r\n\
         tracestate: vendor=abc\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "admin");

    let head = setup.admin.only_raw();
    // Signed for the admin gateway: its container verifies it.
    assert!(verifies(&head, 3, "admin"), "{head}");
    let head = head.to_lowercase();
    assert!(head.starts_with("post /reports?year=2026 "), "{head}");
    assert!(head.contains("x-encore-gateway: admin"), "{head}");
    assert!(!head.contains("x-encore-service"), "{head}");
    assert!(
        head.contains("x-forwarded-host: admin.example.com"),
        "{head}"
    );
    // Who sent it, as this gateway saw it, not as the client claims.
    assert!(head.contains("x-encore-client-ip: 127.0.0.1"), "{head}");
    // And which relay it is, which the signature covers with the rest.
    assert!(head.contains("x-encore-relay-id: "), "{head}");
    assert!(!head.contains("198.51.100.1"), "{head}");
    // No call metadata a client sent is signed for it.
    assert!(!head.contains("api:admin.purge"), "{head}");
    assert_eq!(
        traceparent_of(&head),
        format!("00-{CALLER_TRACE}-{CALLER_SPAN}-00")
    );
    assert_eq!(tracestate_of(&head), Some("vendor=abc"));
    gw.stop.send(true).unwrap();
    gw.served.await.unwrap().unwrap();
    assert!(gw.spans.spans().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_relay_uses_the_remote_gateways_endpoint_sampling_rule() {
    use encore_runtimecfg::sampling::{
        Head, SamplingRule,
        sampling_rule::{Endpoint, Scope},
    };

    let sampler = encore_telemetry::HeadSampler::from_proto(
        &Head {
            ratio: Some(1.0),
            rules: vec![SamplingRule {
                scope: Some(Scope::Endpoint(Endpoint {
                    service: "users".into(),
                    endpoint: "Report".into(),
                })),
                rate: 0.0,
            }],
        },
        |err| panic!("{err}"),
    )
    .unwrap();
    let (telemetry, recorded) = edge_testing::tracer(sampler);
    let mut destination = Setup::signing().await;
    destination.users_routes.push((
        Route {
            service_path: "/internal/reports/{id}".into(),
            ..route("/reports/{id}", "GET", "users")
        },
        service_route("/internal/reports/{id}", "GET", "Report"),
    ));
    let mut slice = destination.slice();
    let gateway = &mut slice
        .infra
        .as_mut()
        .unwrap()
        .resources
        .as_mut()
        .unwrap()
        .gateways[0];
    gateway.encore_name = "admin".into();
    gateway.origins = vec!["https://admin.example.com".into()];
    let routes = crate::edge::EdgeConfig::from_runtime_config(&slice).routes;
    let (gateway, warnings) = ContainerGateway::new(&slice);
    assert!(warnings.is_empty(), "{warnings:?}");
    let (listener, external) = bound();
    let (stop, stopped) = watch::channel(false);
    let served = tokio::spawn(
        gateway
            .with_telemetry(telemetry.with_routes(routes))
            .serve_listeners(Some(listener), None, stopped),
    );
    wait_until_listening(external).await;

    let mut source = Setup::signing().await;
    source.admin.addr = external;
    source.admin_auth = vec![keyed(1, "inbound")];
    let source = source.serve().await;

    let report = "/reports/42?year=2026";
    let internal_report = "/internal/reports/42?year=2026";
    for (path, expected_path, client_flags, sampled) in [
        (report, internal_report, Some("01"), false),
        (report, internal_report, None, false),
        ("/users/42", "/users/42", Some("00"), true),
    ] {
        destination.users.clear();
        let parent = client_flags.map_or_else(String::new, |flags| {
            format!(
                "traceparent: 00-{CALLER_TRACE}-{CALLER_SPAN}-{flags}\r\ntracestate: vendor=abc\r\n"
            )
        });
        let resp = send(
            source.external,
            &format!("GET {path} HTTP/1.1\r\nhost: admin.example.com\r\n{parent}"),
        )
        .await;
        assert_eq!(status(&resp), "200", "{resp}");
        assert_eq!(body(&resp), "users");
        let head = destination.users.only();
        assert!(head.starts_with(&format!("get {expected_path} ")), "{head}");
        let forwarded = traceparent_of(&head);
        assert_eq!(
            forwarded.rsplit('-').next(),
            Some(if sampled { "01" } else { "00" }),
            "{path}, client flags {client_flags:?}"
        );
        if client_flags.is_some() {
            assert_eq!(forwarded.split('-').nth(1), Some(CALLER_TRACE));
            assert_eq!(tracestate_of(&head), Some("vendor=abc"));
        }
        if sampled {
            let spans = wait_for_spans(&recorded, 2).await;
            let (entry, sent) = (server(&spans), client(&spans));
            assert_eq!(hex(&entry.parent_span_id), CALLER_SPAN);
            assert_eq!(sent.parent_span_id, entry.span_id);
            assert_eq!(
                forwarded,
                format!("00-{CALLER_TRACE}-{}-01", hex(&sent.span_id))
            );
        }
    }

    stop.send(true).unwrap();
    served.await.unwrap().unwrap();
    assert_eq!(recorded.spans().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_forwarded_host_picks_the_gateway() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    // As a proxy in front sends it: to the container's own host, naming the
    // one it was sent to.
    let resp = send(
        gw.external,
        "GET /users/3 HTTP/1.1\r\nhost: app-abc123.a.run.app\r\n\
         x-forwarded-host: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "users");

    let resp = send(
        gw.external,
        "GET /reports HTTP/1.1\r\nhost: app-abc123.a.run.app\r\n\
         x-forwarded-host: admin.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "admin");

    // Without it, `Host` picks, and the container's own host picks none.
    let resp = send(
        gw.external,
        "GET /users/3 HTTP/1.1\r\nhost: app-abc123.a.run.app\r\n",
    )
    .await;
    assert_eq!(status(&resp), "421", "{resp}");

    // A forwarded host no gateway answers for leaves the choice to `Host`.
    let resp = send(
        gw.external,
        "GET /users/3 HTTP/1.1\r\nhost: api.example.com\r\n\
         x-forwarded-host: staging-app.encr.app\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "users");
    // Its service is told the host that picked.
    let seen = setup.users.seen.lock().unwrap();
    let head = seen.last().unwrap().to_lowercase();
    assert!(head.contains("x-forwarded-host: api.example.com"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relayed_request_for_a_gateway_here_is_served_as_the_clients() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        &relayed(
            1,
            "inbound",
            "api",
            "GET /users/3",
            "api.example.com",
            "203.0.113.9",
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "users");

    let head = setup.users.only();
    assert!(head.starts_with("get /users/3 "), "{head}");
    assert!(head.contains("x-forwarded-host: api.example.com"), "{head}");
    assert!(head.contains("x-forwarded-for: 203.0.113.9"), "{head}");
    // The relay's own headers end here.
    assert!(!head.contains("x-encore-gateway"), "{head}");
    assert!(!head.contains("x-encore-client-ip"), "{head}");
    assert!(!head.contains("x-encore-meta-svc-auth:"), "{head}");

    // Recorded here, through its gateway, from its client.
    let spans = edge_spans(&gw, 2).await;
    let span = server(&spans);
    assert_eq!(gw.spans.service_of(span).as_deref(), Some("api"));
    assert_eq!(attr(span, "client.address"), Some("203.0.113.9"));
    assert_eq!(attr(span, "server.address"), Some("api.example.com"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relayed_request_for_a_gateway_not_here_is_refused() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    // The admin gateway runs elsewhere: relaying it on could send it back.
    let resp = send(
        gw.external,
        &relayed(
            1,
            "inbound",
            "admin",
            "GET /reports",
            "admin.example.com",
            "203.0.113.9",
        ),
    )
    .await;
    assert_eq!(status(&resp), "421", "{resp}");
    assert_eq!(setup.admin.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relayed_request_whose_signature_does_not_verify_is_refused() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    let resp = send(
        gw.external,
        &relayed(
            9,
            "forged",
            "api",
            "GET /users/3",
            "api.example.com",
            "203.0.113.9",
        ),
    )
    .await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(body(&resp), refused());
    assert_eq!(setup.users.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_noop_a_relayed_request_is_never_relayed_again() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    // Unsigned, it is any public request, but not one to relay.
    let resp = send(
        gw.external,
        "GET /reports HTTP/1.1\r\nhost: container-a:8080\r\nx-encore-gateway: admin\r\n\
         x-forwarded-host: admin.example.com\r\nx-encore-meta-svc-auth-method: noop\r\n",
    )
    .await;
    assert_eq!(status(&resp), "421", "{resp}");
    assert_eq!(setup.admin.count(), 0);

    // For a gateway here, it is served, from the peer: nothing vouches for
    // the client it names.
    let resp = send(
        gw.external,
        "GET /users/3 HTTP/1.1\r\nhost: container-a:8080\r\nx-encore-gateway: api\r\n\
         x-forwarded-host: api.example.com\r\nx-encore-client-ip: 203.0.113.9\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.users.only();
    assert!(head.contains("x-forwarded-for: 127.0.0.1"), "{head}");
    assert!(!head.contains("203.0.113.9"), "{head}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_is_served_once() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    let relay = relayed(
        1,
        "inbound",
        "api",
        "GET /users/3",
        "api.example.com",
        "203.0.113.9",
    );
    let resp = send(gw.external, &relay).await;
    assert_eq!(status(&resp), "200", "{resp}");
    // A captured copy, sent again while its signature still verifies.
    let resp = send(gw.external, &relay).await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(setup.users.count(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_without_an_id_is_refused() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    let headers = signed(
        1,
        "inbound",
        &[
            ("x-encore-gateway", "api"),
            ("x-forwarded-host", "api.example.com"),
            ("x-encore-client-ip", "203.0.113.9"),
        ],
    );
    let resp = send(
        gw.external,
        &format!("GET /users/3 HTTP/1.1\r\nhost: container-a:8080\r\n{headers}"),
    )
    .await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(setup.users.count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relay_whose_client_was_changed_on_the_way_is_refused() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    let relay = relayed(
        1,
        "inbound",
        "api",
        "GET /users/3",
        "api.example.com",
        "203.0.113.9",
    )
    .replace(
        "x-encore-client-ip: 203.0.113.9",
        "x-encore-client-ip: 192.0.2.1",
    );
    let resp = send(gw.external, &relay).await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(setup.users.count(), 0);
}

/// A relayed request is held to the CSRF check where CORS is: not by the edge
/// that relays it, but by the one serving its gateway, with the host the
/// client sent it to (ADR 0010).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_relayed_cross_origin_post_is_judged_where_its_gateway_is_served() {
    let setup = Setup::signing().await;
    let gw = setup.serve().await;

    // Relayed on as it came, for the admin gateway's container to judge.
    let resp = send(
        gw.external,
        "POST /reports HTTP/1.1\r\nhost: admin.example.com\r\ncontent-length: 0\r\n\
         origin: https://evil.example\r\nsec-fetch-site: cross-site\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "admin");

    // Served here, through the api gateway: refused before its service sees it.
    let post = |origin_headers: &str| {
        let relay = relayed(
            1,
            "inbound",
            "api",
            "POST /orders",
            "api.example.com",
            "203.0.113.9",
        );
        format!("{relay}content-length: 0\r\n{origin_headers}")
    };
    let resp = send(
        gw.external,
        &post("origin: https://evil.example\r\nsec-fetch-site: cross-site\r\n"),
    )
    .await;
    assert_eq!(status(&resp), "403", "{resp}");
    assert_eq!(setup.orders.count(), 0);

    // A browser older than Sec-Fetch-Site, on a page of the host the client
    // sent it to, rather than the container's own.
    let resp = send(gw.external, &post("origin: https://api.example.com\r\n")).await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(setup.orders.count(), 1);
}
