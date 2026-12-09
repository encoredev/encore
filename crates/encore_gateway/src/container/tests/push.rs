//! Pub/Sub pushes for this container's services: verified, and delivered to
//! the process of each subscription's service over its push socket, here a
//! fake one recording what it is delivered.

use encore_pubsub_push::testing::{BODY, Google, Process};
use pb::pub_sub_subscription::{GcpConfig, ProviderConfig};
use tonic::Code;

use super::*;

/// The service account pushes are made by, and the audience their tokens
/// are for.
const PUSHER: &str = "pusher@app.iam.gserviceaccount.com";
const AUDIENCE: &str = "https://push.example.com";

/// The setup's push subscriptions, all pushed by [`PUSHER`]:
///
/// - `sub:welcome` for `billing` and `sub:audit` for `users`, for
///   [`AUDIENCE`];
/// - `sub:ship` for `orders`, in another container;
/// - `sub:anyone` for `billing`, for any audience;
/// - `sub:closed` for `billing`, with no push service account.
pub(super) fn subscriptions() -> Vec<pb::PubSubSubscription> {
    let sub = |rid: &str, service: &str, account: Option<&str>, audience: Option<&str>| {
        pb::PubSubSubscription {
            rid: rid.into(),
            push_only: true,
            service_name: service.into(),
            provider_config: Some(ProviderConfig::GcpConfig(GcpConfig {
                project_id: "app".into(),
                push_service_account: account.map(str::to_string),
                push_jwt_audience: audience.map(str::to_string),
            })),
            ..Default::default()
        }
    };
    vec![
        sub("sub:welcome", "billing", Some(PUSHER), Some(AUDIENCE)),
        sub("sub:audit", "users", Some(PUSHER), Some(AUDIENCE)),
        sub("sub:ship", "orders", Some(PUSHER), Some(AUDIENCE)),
        sub("sub:anyone", "billing", Some(PUSHER), None),
        sub("sub:closed", "billing", None, None),
    ]
}

/// A setup whose gateway verifies push tokens with `google`'s key.
async fn setup(google: &Google) -> Setup {
    let mut setup = Setup::new().await;
    setup.push_certs = Some(google.url.clone());
    setup
}

/// Listens at `service`'s push socket in `setup`, answering with `answer`,
/// OK when none.
fn listen(setup: &Setup, service: &str, answer: Option<Code>) -> Process {
    Process::start(&setup.push_socket(service), answer)
}

/// A push of one message to `rid`, as GCP sends it, with `token` as its
/// bearer token if given.
async fn push(addr: SocketAddr, rid: &str, token: Option<&str>) -> String {
    push_as(addr, "POST", rid, token).await
}

async fn push_as(addr: SocketAddr, method: &str, rid: &str, token: Option<&str>) -> String {
    let body = BODY;
    let auth = token.map_or(String::new(), |t| format!("authorization: Bearer {t}\r\n"));
    let request = format!(
        "{method} /__encore/pubsub/push/{rid} HTTP/1.1\r\nhost: container-b\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n{auth}\
         connection: close\r\n\r\n{body}",
        body.len()
    );
    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(request.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    conn.read_to_end(&mut resp).await.unwrap();
    String::from_utf8_lossy(&resp).into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verified_push_goes_to_the_process_of_its_subscriptions_service() {
    let google = Google::start().await;
    let setup = setup(&google).await;
    let billing = listen(&setup, "billing", None);
    let users = listen(&setup, "users", None);
    let gw = setup.serve().await;
    let token = google.token(PUSHER, AUDIENCE);

    let resp = push(gw.external, "sub:welcome", Some(&token)).await;
    assert_eq!(status(&resp), "204", "{resp}");
    let seen = billing.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    let delivery = &seen[0];
    assert_eq!(delivery.subscription_rid, "sub:welcome");
    assert_eq!(delivery.message_id, "m-1");
    assert_eq!(delivery.data, br#"{"user":"ada"}"#);
    assert_eq!(delivery.attributes["source"], "signup-form");
    let spans = edge_spans(&gw, 2).await;
    let (receipt, sent) = (server(&spans), client(&spans));
    assert_eq!(receipt.name, "POST /__encore/pubsub/push/{rid}");
    assert_eq!(sent.parent_span_id, receipt.span_id);
    assert_eq!(sent.trace_id, receipt.trace_id);
    assert_eq!(gw.spans.scope_of(receipt), "encore.runtime");
    assert_eq!(gw.spans.scope_of(sent), "encore.runtime");
    assert_eq!(delivery.delivery_attempt, 2);
    assert_eq!(
        delivery.publish_time,
        Some(prost_types::Timestamp {
            seconds: 1614366835,
            nanos: 749_000_000,
        })
    );
    assert!(users.seen().is_empty());

    // Each service's subscriptions go to its own process.
    let resp = push(gw.external, "sub:audit", Some(&token)).await;
    assert_eq!(status(&resp), "204", "{resp}");
    assert_eq!(users.seen().len(), 1);
    assert_eq!(billing.seen().len(), 1);

    // Push delivery bypasses the services' HTTP servers.
    assert_eq!(setup.billing.count() + setup.users.count(), 0);
    // The keys are fetched once, and cached as Google says to.
    assert_eq!(google.fetches(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_its_process_does_not_acknowledge_is_answered_with_an_error() {
    let google = Google::start().await;
    let setup = setup(&google).await;
    // The handler failed, and the process is not ready.
    listen(&setup, "billing", Some(Code::Aborted));
    listen(&setup, "users", Some(Code::Unavailable));
    let gw = setup.serve().await;
    let token = google.token(PUSHER, AUDIENCE);

    let resp = push(gw.external, "sub:welcome", Some(&token)).await;
    assert_eq!(status(&resp), "500", "{resp}");
    assert_eq!(
        body(&resp),
        error("internal", "the subscription's handler failed")
    );
    let resp = push(gw.external, "sub:audit", Some(&token)).await;
    assert_eq!(status(&resp), "503", "{resp}");
    assert_eq!(
        body(&resp),
        error("unavailable", "the service is currently unavailable")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_before_its_process_listens_is_unavailable() {
    let google = Google::start().await;
    let setup = setup(&google).await;
    let gw = setup.serve().await;
    let token = google.token(PUSHER, AUDIENCE);

    let resp = push(gw.external, "sub:welcome", Some(&token)).await;
    assert_eq!(status(&resp), "503", "{resp}");

    // Once it does, the next delivery goes through.
    let billing = listen(&setup, "billing", None);
    let resp = push(gw.external, "sub:welcome", Some(&token)).await;
    assert_eq!(status(&resp), "204", "{resp}");
    assert_eq!(billing.seen().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_without_valid_credentials_is_refused_before_its_process() {
    let google = Google::start().await;
    let impostor = Google::start().await;
    let setup = setup(&google).await;
    let billing = listen(&setup, "billing", None);
    let gw = setup.serve().await;

    let refused = [
        ("sub:welcome", None),
        ("sub:welcome", Some("not-a-token".to_string())),
        (
            "sub:welcome",
            Some(google.token("someone@else.iam.gserviceaccount.com", AUDIENCE)),
        ),
        (
            "sub:welcome",
            Some(google.token(PUSHER, "https://elsewhere.example.com")),
        ),
        // Signed by a key Google does not have.
        ("sub:welcome", Some(impostor.token(PUSHER, AUDIENCE))),
        // A subscription with no push service account takes no pushes.
        ("sub:closed", Some(google.token(PUSHER, AUDIENCE))),
    ];
    for (rid, token) in refused {
        let resp = push(gw.external, rid, token.as_deref()).await;
        assert_eq!(status(&resp), "401", "{rid} {token:?}: {resp}");
        assert_eq!(
            body(&resp),
            error("unauthenticated", "the push's credentials were refused")
        );
    }
    assert!(billing.seen().is_empty());

    // Without an audience configured, a token for any audience is taken.
    let token = google.token(PUSHER, "https://elsewhere.example.com");
    let resp = push(gw.external, "sub:anyone", Some(&token)).await;
    assert_eq!(status(&resp), "204", "{resp}");

    // A push is a POST.
    let token = google.token(PUSHER, AUDIENCE);
    let resp = push_as(gw.external, "PUT", "sub:welcome", Some(&token)).await;
    assert_eq!(status(&resp), "405", "{resp}");
    assert_eq!(billing.seen().len(), 1);
}
