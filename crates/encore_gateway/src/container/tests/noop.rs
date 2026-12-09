//! Calls between containers under `noop` (gateway ADR 0007): the app's
//! where the public does not reach the container, with the caller they name,
//! and public requests where it does.

use super::*;

/// The usual container, hosting `api`, with `orders` in a pod the public
/// does not reach, as Kubernetes runs one process per service: the gateway's
/// container and the pod, each running.
async fn split() -> (Running, Setup, Running) {
    let pod = Setup::private(&["orders"]).await;
    let pod_gw = pod.serve().await;
    let mut front = Setup::new().await;
    front.orders_url = Some(format!("http://{}", pod_gw.external));
    let front_gw = front.serve().await;
    (front_gw, pod, pod_gw)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_reaches_a_service_in_a_pod_the_public_does_not_reach() {
    let (front_gw, pod, pod_gw) = split().await;

    let resp = send(
        front_gw.external,
        "POST /orders HTTP/1.1\r\nhost: api.example.com\r\ncontent-length: 0\r\n\
         x-encore-meta-caller: api:admin.Purge\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "orders");
    let head = pod.orders.only();
    assert!(head.starts_with("post /orders "), "{head}");
    assert!(
        head.contains("x-encore-meta-svc-auth-method: noop"),
        "{head}"
    );
    // A public request, whatever its client claimed.
    assert!(!head.contains("x-encore-meta-caller"), "{head}");

    // Its span in the pod is the service's, as a call's, not one under the
    // gateway's resource for a host it does not serve.
    let spans = edge_spans(&pod_gw, 2).await;
    let server = spans
        .iter()
        .find(|s| s.kind == edge_testing::SERVER)
        .unwrap_or_else(|| panic!("no server span in {spans:?}"));
    assert_eq!(pod_gw.spans.service_of(server).as_deref(), Some("orders"));
    assert_eq!(attr(server, "error.type"), None, "{server:?}");
}

/// A service's call reaches another's endpoint that no gateway routes, as
/// its caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_calls_a_private_endpoint_in_a_pod_the_public_does_not_reach() {
    let (front_gw, pod, _pod_gw) = split().await;

    // As a service in the gateway's container sends it: `noop`, which its
    // slice says.
    let resp = send(
        front_gw.egress,
        "POST /refunds HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: 0\r\n\
         x-encore-service: orders\r\nx-encore-meta-version: 1\r\n\
         x-encore-meta-caller: api:checkout.Pay\r\nx-encore-meta-svc-auth-method: noop\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(body(&resp), "orders");
    let head = pod.orders.only();
    assert!(head.starts_with("post /refunds "), "{head}");
    assert!(
        head.contains("x-encore-meta-caller: api:checkout.pay"),
        "{head}"
    );
    assert!(
        head.contains("x-encore-meta-svc-auth-method: noop"),
        "{head}"
    );
}

/// The network vouches for a call's caller, never for a cron job's run: a
/// service's call is not one, in its own container or in a pod.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn under_noop_a_services_call_is_never_a_cron_run() {
    let (front_gw, pod, _pod_gw) = split().await;
    let front = Setup::new().await;
    let local_gw = front.serve().await;
    let call = |service: &str| {
        format!(
            "POST /refunds HTTP/1.1\r\nhost: 127.0.0.1\r\ncontent-length: 0\r\n\
             x-encore-service: {service}\r\nx-encore-meta-caller: api:checkout.Pay\r\n\
             x-encore-meta-svc-auth-method: noop\r\nx-encore-cron-trigger: scheduled\r\n\
             x-encore-cron-execution: forged\r\n"
        )
    };

    let resp = send(local_gw.egress, &call("billing")).await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = front.billing.only();
    assert!(!head.contains("x-encore-cron-"), "{head}");
    assert!(
        head.contains("x-encore-meta-caller: api:checkout.pay"),
        "{head}"
    );

    let resp = send(front_gw.egress, &call("orders")).await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = pod.orders.only();
    assert!(!head.contains("x-encore-cron-"), "{head}");
    assert!(
        head.contains("x-encore-meta-caller: api:checkout.pay"),
        "{head}"
    );
}

/// Whatever reaches the pod is trusted as the app: its network is what
/// vouches for the caller, as for v1's services.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pod_the_public_does_not_reach_takes_unsigned_calls_as_the_apps() {
    let pod = Setup::private(&["orders"]).await;
    let gw = pod.serve().await;

    let resp = send(
        gw.external,
        "POST /refunds HTTP/1.1\r\nhost: orders.app.svc.cluster.local\r\ncontent-length: 0\r\n\
         x-encore-service: orders\r\nx-encore-meta-caller: api:checkout.Pay\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = pod.orders.only();
    assert!(head.starts_with("post /refunds "), "{head}");
    assert!(
        head.contains("x-encore-meta-caller: api:checkout.pay"),
        "{head}"
    );
    // The service verifies nothing itself.
    assert!(
        head.contains("x-encore-meta-svc-auth-method: noop"),
        "{head}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsigned_call_for_a_service_a_pod_does_not_run_is_misdirected() {
    let pod = Setup::private(&["orders"]).await;
    let gw = pod.serve().await;

    let resp = send(
        gw.external,
        "POST /charge HTTP/1.1\r\nhost: orders.app.svc.cluster.local\r\ncontent-length: 0\r\n\
         x-encore-service: billing\r\nx-encore-meta-caller: api:checkout.Pay\r\n",
    )
    .await;
    assert_eq!(status(&resp), "421", "{resp}");
    assert_eq!(
        body(&resp),
        error(
            "unavailable",
            "the called service does not run in this container"
        )
    );
    assert_eq!(pod.billing.count(), 0);
    assert_eq!(pod.orders.count(), 0);
}

/// Only the platform's signature vouches for the platform as the caller, or
/// for a cron job's run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unsigned_call_cannot_claim_the_platform_or_a_cron_run() {
    let pod = Setup::private(&["orders"]).await;
    let gw = pod.serve().await;

    let resp = send(
        gw.external,
        &format!(
            "POST /refunds HTTP/1.1\r\nhost: orders.app.svc.cluster.local\r\n\
             content-length: 0\r\nx-encore-service: orders\r\n\
             x-encore-meta-caller: {}\r\nx-encore-cron-trigger: scheduled\r\n\
             x-encore-cron-execution: run-1\r\n",
            platform::CALLER
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    let head = pod.orders.only();
    assert!(!head.contains("x-encore-meta-caller"), "{head}");
    assert!(!head.contains("x-encore-cron-"), "{head}");
}

/// Beside a key, as while signing is being turned on, a call that is not
/// signed is still the app's, and one that claims a signature is held to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn beside_a_key_a_pod_takes_unsigned_calls_and_verifies_signed_ones() {
    let mut pod = Setup::private(&["orders"]).await;
    pod.auth_methods = vec![keyed(1, "inbound"), noop()];
    let gw = pod.serve().await;

    let resp = send(
        gw.external,
        "POST /refunds HTTP/1.1\r\nhost: orders.app.svc.cluster.local\r\ncontent-length: 0\r\n\
         x-encore-service: orders\r\nx-encore-meta-caller: api:checkout.Pay\r\n\
         x-encore-meta-svc-auth-method: noop\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(
        pod.orders
            .only()
            .contains("x-encore-meta-caller: api:checkout.pay")
    );
    pod.orders.clear();

    let meta = [
        ("x-encore-service", "orders"),
        ("x-encore-meta-caller", "api:checkout.Pay"),
    ];
    let resp = send(
        gw.external,
        &format!(
            "POST /refunds HTTP/1.1\r\nhost: orders.app.svc.cluster.local\r\n\
             content-length: 0\r\n{}",
            signed(1, "inbound", &meta)
        ),
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert!(
        pod.orders
            .only()
            .contains("x-encore-meta-caller: api:checkout.pay")
    );
    pod.orders.clear();

    let resp = send(
        gw.external,
        &format!(
            "POST /refunds HTTP/1.1\r\nhost: orders.app.svc.cluster.local\r\n\
             content-length: 0\r\n{}",
            signed(1, "guessed", &meta)
        ),
    )
    .await;
    assert_eq!(status(&resp), "401", "{resp}");
    assert_eq!(body(&resp), refused());
    assert_eq!(pod.orders.count(), 0);
}

/// A client that reaches a container hosting a gateway gets no private
/// access by naming a service and a caller under `noop`: the request is a
/// public one, routed by the gateway, which routes no private endpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_client_naming_a_service_gets_no_private_access() {
    let setup = Setup::new().await;
    let gw = setup.serve().await;

    // `billing`'s `/charge` is on no gateway.
    for (host, want) in [("api.example.com", "404"), ("container-b:8080", "421")] {
        let resp = send(
            gw.external,
            &format!(
                "POST /charge HTTP/1.1\r\nhost: {host}\r\ncontent-length: 0\r\n\
                 x-encore-service: billing\r\nx-encore-meta-caller: api:checkout.Pay\r\n\
                 x-encore-meta-svc-auth-method: noop\r\n"
            ),
        )
        .await;
        assert_eq!(status(&resp), want, "{host}: {resp}");
    }
    assert_eq!(setup.billing.count(), 0);
}

/// A frontend's service is reached through a gateway, as any service is
/// (ADR 0008), so a container running it alone takes no public requests:
/// an unsigned call to it is the app's, as to any service there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pod_running_a_frontends_service_takes_no_public_requests() {
    let mut pod = Setup::private(&["billing"]).await;
    pod.frontends = vec![pb::Frontend {
        rid: "fe:shop".into(),
        encore_name: "shop".into(),
        service: "billing".into(),
        origins: vec!["https://shop.example.com".into()],
    }];
    let gw = pod.serve().await;
    let resp = send(
        gw.external,
        "POST /charge HTTP/1.1\r\nhost: billing.app.svc.cluster.local\r\ncontent-length: 0\r\n\
         x-encore-service: billing\r\nx-encore-meta-caller: api:checkout.Pay\r\n",
    )
    .await;
    assert_eq!(status(&resp), "200", "{resp}");
    assert_eq!(pod.billing.count(), 1);

    // Nor is its frontend's host one the edge answers for.
    let resp = send(gw.external, "GET / HTTP/1.1\r\nhost: shop.example.com\r\n").await;
    assert_eq!(status(&resp), "421", "{resp}");
    assert_eq!(pod.billing.count(), 1);
}
