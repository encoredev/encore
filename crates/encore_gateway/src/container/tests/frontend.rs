//! A frontend a service hosts is reached through the gateways whose routes
//! reach its service, as any service is (gateway ADR 0008): its origins pick
//! nothing at the edge, and no request is passed to its service past a
//! gateway's routes, CORS, Middleware or auth.

use super::*;

/// The setup with `users`, here, hosting `web` at the `api` gateway's
/// origin, as a deployer lists a frontend whose service that gateway routes;
/// `billing`, here, hosting `shop` at a host of its own; `orders`, in
/// another container, hosting its own at a host of its own; and the static
/// `docs`.
async fn with_frontends(signing: bool) -> Setup {
    let mut setup = if signing {
        Setup::signing().await
    } else {
        Setup::new().await
    };
    let frontend = |name: &str, service: &str, origins: &[&str]| pb::Frontend {
        rid: format!("fe:{name}"),
        encore_name: name.into(),
        service: service.into(),
        origins: origins.iter().map(|o| o.to_string()).collect(),
    };
    setup.frontends = vec![
        frontend("web", "users", &["https://api.example.com"]),
        frontend(
            "shop",
            "billing",
            &["https://shop.example.com", "https://*.shop.example.com"],
        ),
        frontend("orders", "orders", &["https://orders.example.com"]),
        frontend("docs", "", &["https://docs.example.com"]),
    ];
    setup
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frontends_own_host_reaches_nothing() {
    let setup = with_frontends(false).await;
    let gw = setup.serve().await;

    for host in [
        "shop.example.com",
        "eu.shop.example.com",
        "orders.example.com",
        "docs.example.com",
    ] {
        let resp = send(
            gw.external,
            &format!("GET /_next/static/app.js HTTP/1.1\r\nhost: {host}\r\n"),
        )
        .await;
        assert_eq!(status(&resp), "421", "{host}: {resp}");
    }
    assert_eq!(
        setup.users.count() + setup.billing.count() + setup.orders.count(),
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frontend_at_its_gateways_origins_is_served_through_the_gateway() {
    let setup = with_frontends(false).await;
    let gw = setup.serve().await;

    // What the gateway routes reaches the service, as the gateway's: its
    // CORS policy, call metadata stripped, and an edge span.
    let resp = send(
        gw.external,
        "GET /users/1 HTTP/1.1\r\nhost: api.example.com\r\norigin: https://app.example.com\r\n\
         x-encore-meta-caller: api:x.Y\r\nx-encore-frontend: web\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "users");
    assert!(
        resp.to_lowercase()
            .contains("access-control-allow-origin: https://app.example.com"),
        "{resp}"
    );
    let head = setup.users.only();
    assert!(head.starts_with("get /users/1 "), "{head}");
    assert!(!head.contains("api:x.y"), "{head}");
    assert!(!head.contains("x-encore-frontend"), "{head}");

    // What it does not route is the gateway's to answer.
    let resp = send(
        gw.external,
        "GET /_next/static/app.js HTTP/1.1\r\nhost: api.example.com\r\n",
    )
    .await;
    assert_eq!(status(&resp), "404", "{resp}");
    assert_eq!(body(&resp), error("not_found", "endpoint not found"));
    assert_eq!(setup.users.count(), 1);

    // Each has the gateway's edge span.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut edge: Vec<String> = gw
        .spans
        .spans()
        .into_iter()
        .filter(|s| s.parent_span_id.is_empty())
        .map(|s| s.name)
        .collect();
    edge.sort();
    assert_eq!(edge, ["GET", "GET /users/{id}"]);
}

/// A public request another container's gateway relayed here for the
/// frontend `frontend`, as gateways before ADR 0008 did, signed with key
/// `id`, from `client`, sent to `host`.
fn relayed(id: u32, key: &str, frontend: &str, target: &str, host: &str, client: &str) -> String {
    let headers = signed(
        id,
        key,
        &[
            ("x-encore-frontend", frontend),
            ("x-forwarded-host", host),
            ("x-encore-client-ip", client),
            (
                "x-encore-relay-id",
                &format!("{frontend}-{target}-{client}"),
            ),
        ],
    );
    format!("{target} HTTP/1.1\r\nhost: container-a:8080\r\n{headers}")
}

/// `x-encore-frontend` names nothing: a request with it, signed or not, is
/// a public request as any other, picked by its host, from the peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_naming_a_frontend_is_no_relay() {
    let setup = with_frontends(true).await;
    let gw = setup.serve().await;

    for (id, key) in [(1, "inbound"), (9, "forged")] {
        let resp = send(
            gw.external,
            &relayed(
                id,
                key,
                "shop",
                "GET /checkout",
                "shop.example.com",
                "203.0.113.9",
            ),
        )
        .await;
        assert_eq!(status(&resp), "421", "{key}: {resp}");
    }
    assert_eq!(setup.billing.count(), 0);

    let resp = send(
        gw.external,
        &relayed(
            1,
            "inbound",
            "web",
            "GET /users/1",
            "api.example.com",
            "203.0.113.9",
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = setup.users.only();
    assert!(head.contains("x-forwarded-for: 127.0.0.1"), "{head}");
    assert!(!head.contains("203.0.113.9"), "{head}");
    assert!(!head.contains("x-encore-frontend"), "{head}");
    assert!(!head.contains("x-encore-relay-id"), "{head}");
}
