use super::testing::{BODY, Google, Process};
use super::*;

/// The service account pushes are made by, and the audience their tokens
/// are for.
const PUSHER: &str = "pusher@app.iam.gserviceaccount.com";
const AUDIENCE: &str = "https://push.example.com";

fn sub(account: Option<&str>, audience: Option<&str>) -> Subscription {
    Subscription {
        topic: "signups".into(),
        name: "welcome".into(),
        service: "billing".into(),
        worker: None,
        service_account: account.map(str::to_string),
        audience: audience.map(str::to_string),
        ack_deadline: None,
    }
}

fn bearer(token: &str) -> http::HeaderMap {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::AUTHORIZATION,
        format!("Bearer {token}").parse().unwrap(),
    );
    headers
}

fn request<'a>(method: &'a http::Method, headers: &'a http::HeaderMap) -> PushRequest<'a> {
    PushRequest {
        method,
        headers,
        rid: "sub:welcome",
        tracer: None,
    }
}

/// A body that must not be read.
async fn unread() -> Result<Vec<u8>, String> {
    panic!("the body is read before the token is verified")
}

/// `pusher` taking a push of [`BODY`] for `sub:welcome`, with `headers`,
/// to `socket`.
async fn take(
    pusher: &Pusher,
    method: http::Method,
    headers: &http::HeaderMap,
    sub: &Subscription,
    socket: Option<&Path>,
) -> Answer {
    let body = async { Ok(BODY.as_bytes().to_vec()) };
    pusher
        .take(request(&method, headers), sub, socket, body)
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_verified_push_is_delivered_and_acknowledged() {
    let google = Google::start().await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("billing.sock");
    let process = Process::start(&socket, None);
    let pusher = google.pusher();
    let headers = bearer(&google.token(PUSHER, AUDIENCE));
    let sub = sub(Some(PUSHER), Some(AUDIENCE));

    let answer = take(&pusher, http::Method::POST, &headers, &sub, Some(&socket)).await;
    assert_eq!(answer, Answer::Acked);
    let seen = process.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].subscription_rid, "sub:welcome");
    assert_eq!(seen[0].message_id, "m-1");
    assert_eq!(seen[0].data, br#"{"user":"ada"}"#);
    assert_eq!(seen[0].delivery_attempt, 2);

    // The keys are fetched once, and cached as Google says to.
    let answer = take(&pusher, http::Method::POST, &headers, &sub, Some(&socket)).await;
    assert_eq!(answer, Answer::Acked);
    assert_eq!(google.fetches(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_token_is_answered_401_before_the_body_is_read() {
    let google = Google::start().await;
    let impostor = Google::start().await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("billing.sock");
    let process = Process::start(&socket, None);
    let pusher = google.pusher();

    let refused = [
        (http::HeaderMap::new(), sub(Some(PUSHER), Some(AUDIENCE))),
        (bearer("not-a-token"), sub(Some(PUSHER), Some(AUDIENCE))),
        (
            bearer(&google.token("someone@else.iam.gserviceaccount.com", AUDIENCE)),
            sub(Some(PUSHER), Some(AUDIENCE)),
        ),
        (
            bearer(&google.token(PUSHER, "https://elsewhere.example.com")),
            sub(Some(PUSHER), Some(AUDIENCE)),
        ),
        // Signed by a key Google does not have.
        (
            bearer(&impostor.token(PUSHER, AUDIENCE)),
            sub(Some(PUSHER), Some(AUDIENCE)),
        ),
        // A subscription with no push service account takes no pushes.
        (bearer(&google.token(PUSHER, AUDIENCE)), sub(None, None)),
    ];
    for (headers, sub) in refused {
        let answer = pusher
            .take(
                request(&http::Method::POST, &headers),
                &sub,
                Some(&socket),
                unread(),
            )
            .await;
        assert_eq!(answer.status(), 401, "{headers:?} {sub:?}: {answer:?}");
    }
    assert!(process.seen().is_empty());

    // Without an audience configured, a token for any audience is taken.
    let headers = bearer(&google.token(PUSHER, "https://elsewhere.example.com"));
    let answer = take(
        &pusher,
        http::Method::POST,
        &headers,
        &sub(Some(PUSHER), None),
        Some(&socket),
    )
    .await;
    assert_eq!(answer, Answer::Acked);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_is_a_post_with_a_push_body() {
    let google = Google::start().await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("billing.sock");
    let process = Process::start(&socket, None);
    let pusher = google.pusher();
    let headers = bearer(&google.token(PUSHER, AUDIENCE));
    let sub = sub(Some(PUSHER), Some(AUDIENCE));

    let answer = take(&pusher, http::Method::PUT, &headers, &sub, Some(&socket)).await;
    assert_eq!(answer.status(), 405);

    for body in [Ok(b"not json".to_vec()), Err("too large".to_string())] {
        let answer = pusher
            .take(
                request(&http::Method::POST, &headers),
                &sub,
                Some(&socket),
                async { body },
            )
            .await;
        assert_eq!(answer.status(), 400, "{answer:?}");
    }
    assert!(process.seen().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_not_read_by_the_deadline_is_answered_408() {
    let google = Google::start().await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("billing.sock");
    let process = Process::start(&socket, None);
    let pusher = google
        .pusher()
        .with_body_deadline(std::time::Duration::from_millis(200));
    let headers = bearer(&google.token(PUSHER, AUDIENCE));
    let sub = sub(Some(PUSHER), Some(AUDIENCE));

    // A body trickled forever.
    let body = std::future::pending::<Result<Vec<u8>, String>>();
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        pusher.take(
            request(&http::Method::POST, &headers),
            &sub,
            Some(&socket),
            body,
        ),
    )
    .await
    .expect("the deadline ends the read");
    assert_eq!(answer.status(), 408, "{answer:?}");
    assert!(process.seen().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handler_past_the_ack_deadline_is_answered_504() {
    use encore_telemetry::Pipeline;
    use encore_telemetry::semconv::attr;

    let google = Google::start().await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("billing.sock");
    let process = Process::hung(&socket);
    let pusher = google.pusher();
    let headers = bearer(&google.token(PUSHER, AUDIENCE));

    // The deadline counts from the push's arrival, so the key set is
    // fetched first: on a loaded machine the fetch alone can use it up,
    // and the handler is never called.
    let warm = dir.path().join("warm.sock");
    let _warm = Process::start(&warm, None);
    let sub = sub(Some(PUSHER), Some(AUDIENCE));
    let answer = take(&pusher, http::Method::POST, &headers, &sub, Some(&warm)).await;
    assert_eq!(answer, Answer::Acked);

    let sub = Subscription {
        ack_deadline: Some(std::time::Duration::from_secs(1)),
        ..sub
    };
    let (pipeline, recorded) = Pipeline::for_test();
    let tracer =
        pipeline.scoped_tracer(encore_telemetry::scope::RUNTIME, env!("CARGO_PKG_VERSION"));
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        pusher.take(
            PushRequest {
                tracer: Some(&tracer),
                ..request(&http::Method::POST, &headers)
            },
            &sub,
            Some(&socket),
            async { Ok(BODY.as_bytes().to_vec()) },
        ),
    )
    .await
    .expect("the ack deadline ends the delivery");
    assert_eq!(answer.status(), 504, "{answer:?}");
    assert_eq!(process.seen().len(), 1);
    let spans = recorded.spans();
    assert_eq!(spans.len(), 2);
    assert_eq!(int_attr(&spans[0], attr::ENCORE_GRPC_STATUS_CODE), Some(4));
    assert_eq!(
        int_attr(&spans[1], attr::HTTP_RESPONSE_STATUS_CODE),
        Some(504)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_body_read_past_the_ack_deadline_is_answered_504_undelivered() {
    let google = Google::start().await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("billing.sock");
    let process = Process::start(&socket, None);
    let pusher = google.pusher();
    let headers = bearer(&google.token(PUSHER, AUDIENCE));
    let sub = Subscription {
        ack_deadline: Some(std::time::Duration::from_millis(200)),
        ..sub(Some(PUSHER), Some(AUDIENCE))
    };

    // The body arrives, within the body deadline but past the ack deadline.
    let body = async {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        Ok(BODY.as_bytes().to_vec())
    };
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        pusher.take(
            request(&http::Method::POST, &headers),
            &sub,
            Some(&socket),
            body,
        ),
    )
    .await
    .expect("the ack deadline ends the read");
    assert_eq!(answer.status(), 504, "{answer:?}");
    assert!(process.seen().is_empty());
}

#[test]
fn a_push_is_given_at_most_the_longest_ack_deadline() {
    let mut sub = sub(Some(PUSHER), None);
    assert_eq!(sub.ack_budget(), MAX_ACK_DEADLINE);
    sub.ack_deadline = Some(std::time::Duration::from_secs(30));
    assert_eq!(sub.ack_budget(), std::time::Duration::from_secs(30));
    sub.ack_deadline = Some(std::time::Duration::from_secs(3600));
    assert_eq!(sub.ack_budget(), MAX_ACK_DEADLINE);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_its_process_cannot_take_is_unavailable() {
    let google = Google::start().await;
    let dir = tempfile::tempdir().unwrap();
    let pusher = google.pusher();
    let headers = bearer(&google.token(PUSHER, AUDIENCE));
    let sub = sub(Some(PUSHER), Some(AUDIENCE));

    // No push socket, and one nothing listens on yet.
    let answer = take(&pusher, http::Method::POST, &headers, &sub, None).await;
    assert_eq!(answer.status(), 503);
    let socket = dir.path().join("billing.sock");
    let answer = take(&pusher, http::Method::POST, &headers, &sub, Some(&socket)).await;
    assert_eq!(answer.status(), 503);

    // Once it listens, the next delivery goes through.
    let process = Process::start(&socket, None);
    let answer = take(&pusher, http::Method::POST, &headers, &sub, Some(&socket)).await;
    assert_eq!(answer, Answer::Acked);
    assert_eq!(process.seen().len(), 1);
}

#[test]
fn a_push_body_is_read_as_gcp_sends_it() {
    let body = br#"{
        "message": {
            "attributes": {"source": "signup-form"},
            "data": "eyJ1c2VyIjoiYWRhIn0=",
            "messageId": "2070443601311540",
            "message_id": "2070443601311540",
            "publishTime": "2021-02-26T19:13:55.749Z",
            "publish_time": "2021-02-26T19:13:55.749Z",
            "orderingKey": "user-1"
        },
        "subscription": "projects/myproject/subscriptions/mysubscription",
        "deliveryAttempt": 5
    }"#;
    let delivery = parse("sub:welcome", body).unwrap();
    assert_eq!(delivery.subscription_rid, "sub:welcome");
    assert_eq!(delivery.message_id, "2070443601311540");
    assert_eq!(delivery.data, br#"{"user":"ada"}"#);
    assert_eq!(delivery.attributes["source"], "signup-form");
    assert_eq!(
        delivery.publish_time,
        Some(prost_types::Timestamp {
            seconds: 1614366835,
            nanos: 749_000_000
        })
    );
    assert_eq!(delivery.delivery_attempt, 5);
    assert_eq!(delivery.ordering_key, "user-1");

    // GCP leaves out what a message lacks.
    let bare = br#"{"message": {"messageId": "1", "publishTime": "2021-02-26T19:13:55Z"},
                    "subscription": "s"}"#;
    let delivery = parse("sub:welcome", bare).unwrap();
    assert!(delivery.data.is_empty() && delivery.attributes.is_empty());
    assert!(delivery.ordering_key.is_empty());
    assert_eq!(delivery.delivery_attempt, 0);

    for bad in [
        &b"not json"[..],
        br#"{"message": {"messageId": "1", "publishTime": "yesterday"}}"#,
        br#"{"message": {"messageId": "1", "publishTime": "2021-02-26T19:13:55Z", "data": "!"}}"#,
    ] {
        assert!(parse("sub:welcome", bad).is_err());
    }
}

#[test]
fn only_an_acknowledged_delivery_is_a_success() {
    assert_eq!(refusal(tonic::Status::aborted("boom")).status(), 500);
    assert_eq!(refusal(tonic::Status::unavailable("later")).status(), 503);
    assert_eq!(refusal(tonic::Status::not_found("who")).status(), 404);
    assert_eq!(
        refusal(tonic::Status::invalid_argument("what")).status(),
        400
    );
    assert_eq!(refusal(tonic::Status::internal("h2")).status(), 503);
    assert_eq!(Answer::Acked.status(), 204);
}

#[test]
fn push_subscriptions_are_read_with_their_push_config() {
    use pb::pub_sub_subscription::{GcpConfig, ProviderConfig};
    let cfg = pb::RuntimeConfig {
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                pubsub_clusters: vec![pb::PubSubCluster {
                    subscriptions: vec![
                        pb::PubSubSubscription {
                            rid: "sub:1".into(),
                            topic_encore_name: "signups".into(),
                            subscription_encore_name: "welcome".into(),
                            push_only: true,
                            service_name: "mailer".into(),
                            provider_config: Some(ProviderConfig::GcpConfig(GcpConfig {
                                push_service_account: Some(PUSHER.into()),
                                push_jwt_audience: Some(AUDIENCE.into()),
                                ..Default::default()
                            })),
                            ack_deadline: Some(prost_types::Duration {
                                seconds: 30,
                                nanos: 0,
                            }),
                            ..Default::default()
                        },
                        // Pulled.
                        pb::PubSubSubscription {
                            rid: "sub:2".into(),
                            service_name: "mailer".into(),
                            ..Default::default()
                        },
                        // Pushed to a Worker of mailer's.
                        pb::PubSubSubscription {
                            rid: "sub:3".into(),
                            topic_encore_name: "signups".into(),
                            subscription_encore_name: "audit".into(),
                            push_only: true,
                            service_name: "mailer".into(),
                            worker: Some("sender".into()),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }),
            credentials: None,
        }),
        ..Default::default()
    };
    let subs = subscriptions(&cfg);
    assert_eq!(
        subs,
        HashMap::from([
            (
                "sub:1".to_string(),
                Subscription {
                    topic: "signups".into(),
                    name: "welcome".into(),
                    service: "mailer".into(),
                    worker: None,
                    service_account: Some(PUSHER.into()),
                    audience: Some(AUDIENCE.into()),
                    ack_deadline: Some(std::time::Duration::from_secs(30)),
                }
            ),
            (
                "sub:3".to_string(),
                Subscription {
                    topic: "signups".into(),
                    name: "audit".into(),
                    service: "mailer".into(),
                    worker: Some("sender".into()),
                    service_account: None,
                    audience: None,
                    ack_deadline: None,
                }
            ),
        ])
    );
    // Each is delivered to its process's push socket.
    assert_eq!(subs["sub:1"].process(), "mailer");
    assert_eq!(subs["sub:3"].process(), "mailer.sender");
}

#[test]
fn errors_are_in_encores_json_form() {
    assert_eq!(
        error_body("not_found", "no \"push\" here"),
        br#"{"code":"not_found","message":"no \"push\" here","details":null}"#
    );
}

#[tokio::test]
async fn verified_push_roots_one_trace_per_attempt_and_propagates_the_handoff() {
    use encore_telemetry::otlp::trace::v1::span::SpanKind;
    use encore_telemetry::semconv::attr;
    use encore_telemetry::{Pipeline, SpanContext, SpanContextExt as _};

    let google = Google::start().await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("billing.sock");
    let process = Process::start(&socket, None);
    let pusher = google.pusher();
    let mut headers = bearer(&google.token(PUSHER, AUDIENCE));
    let http_parent = "00-11111111111111111111111111111111-1111111111111111-01";
    headers.insert("traceparent", http_parent.parse().unwrap());
    let publisher = "00-22222222222222222222222222222222-2222222222222222-01";
    let sub = sub(Some(PUSHER), Some(AUDIENCE));
    // The publisher's sampled bit overrides the head rule.
    let (pipeline, recorded) = Pipeline::for_test_with_head_ratio(0.0);
    let tracer =
        pipeline.scoped_tracer(encore_telemetry::scope::RUNTIME, env!("CARGO_PKG_VERSION"));
    let mut traces = Vec::new();
    for i in 0..2 {
        let answer = pusher
            .take(
                PushRequest {
                    tracer: Some(&tracer),
                    ..request(&http::Method::POST, &headers)
                },
                &sub,
                Some(&socket),
                async { Ok(message_body(&[("encore_traceparent", publisher)])) },
            )
            .await;
        assert_eq!(answer.status(), 204);
        let items = recorded.drain();
        let spans: Vec<_> = items.iter().map(|i| i.span().unwrap()).collect();
        assert_eq!(spans.len(), 2);
        assert!(spans.iter().all(|s| s.scope.name() == "encore.runtime"));
        let client = &spans[0].span;
        let receipt = &spans[1].span;
        assert_eq!(receipt.name, "POST /__encore/pubsub/push/{rid}");
        assert_eq!(receipt.kind, SpanKind::Server as i32);
        let subscription = receipt
            .attributes
            .iter()
            .find(|kv| kv.key == attr::ENCORE_PUBSUB_SUBSCRIPTION)
            .and_then(|kv| kv.value.as_ref()?.value.as_ref());
        assert_eq!(
            subscription,
            Some(
                &encore_telemetry::otlp::common::v1::any_value::Value::StringValue(
                    sub.name.clone()
                )
            )
        );
        assert!(receipt.parent_span_id.is_empty());
        assert_eq!(client.name, "encore.runtime.push.v1.PubSubPush/Deliver");
        assert_eq!(client.kind, SpanKind::Client as i32);
        assert_eq!(client.parent_span_id, receipt.span_id);
        assert_eq!(client.trace_id, receipt.trace_id);
        assert!(client.start_time_unix_nano >= receipt.start_time_unix_nano);
        assert!(client.end_time_unix_nano <= receipt.end_time_unix_nano);
        assert_eq!(
            int_attr(receipt, attr::HTTP_RESPONSE_STATUS_CODE),
            Some(204)
        );
        assert_eq!(int_attr(client, attr::ENCORE_GRPC_STATUS_CODE), Some(0));
        let sent = process.traceparents();
        let parent = SpanContext::parse_traceparent(sent[i].as_deref().unwrap(), None).unwrap();
        assert_eq!(parent.trace_id().to_bytes().as_slice(), receipt.trace_id);
        assert_eq!(parent.span_id().to_bytes().as_slice(), client.span_id);
        assert!(parent.is_sampled());
        for upstream in [http_parent, publisher] {
            assert_ne!(
                parent.trace_id(),
                SpanContext::parse_traceparent(upstream, None)
                    .unwrap()
                    .trace_id()
            );
        }
        assert_eq!(
            process.seen()[i].attributes["encore_traceparent"],
            publisher
        );
        traces.push(parent.trace_id());
    }
    assert_ne!(traces[0], traces[1]);
}

#[tokio::test]
async fn push_transport_uses_delivery_sampling_and_propagates_unsampled_context() {
    use encore_runtimecfg::sampling::{Head, SamplingRule, sampling_rule};
    use encore_telemetry::{HeadSampler, Pipeline, SpanContext, SpanContextExt as _};

    let google = Google::start().await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("billing.sock");
    let process = Process::start(&socket, None);
    let pusher = google.pusher();
    let mut headers = bearer(&google.token(PUSHER, AUDIENCE));
    headers.insert("x-encore-force-trace-sample", "true".parse().unwrap());
    let sub = sub(Some(PUSHER), Some(AUDIENCE));
    let unsampled = "00-22222222222222222222222222222222-2222222222222222-02";
    let subscription =
        sampling_rule::Scope::PubsubSubscription(sampling_rule::PubSubSubscription {
            topic: "signups".into(),
            subscription: "welcome".into(),
        });
    let topic = sampling_rule::Scope::Topic("signups".into());
    for (i, (scope, rate, attrs, sampled)) in [
        (None, 0.0, vec![], false),
        (Some(topic.clone()), 1.0, vec![], true),
        (
            Some(subscription.clone()),
            0.0,
            vec![("encore_traceparent", "malformed")],
            false,
        ),
        (
            Some(subscription.clone()),
            1.0,
            vec![("encore_traceparent", unsampled)],
            false,
        ),
        (
            Some(topic),
            1.0,
            vec![
                ("encore_traceparent", unsampled),
                ("encore_force_trace", "TRUE"),
            ],
            false,
        ),
        (
            Some(subscription),
            0.0,
            vec![
                ("encore_traceparent", unsampled),
                ("encore_force_trace", "true"),
            ],
            true,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let default = if scope.is_some() { 1.0 - rate } else { rate };
        let head = HeadSampler::from_proto(
            &Head {
                ratio: Some(default),
                rules: scope
                    .map(|scope| SamplingRule {
                        rate,
                        scope: Some(scope),
                    })
                    .into_iter()
                    .collect(),
            },
            |err| panic!("{err}"),
        )
        .unwrap();
        let (pipeline, recorded) = Pipeline::for_test_with_head_ratio(head);
        let tracer =
            pipeline.scoped_tracer(encore_telemetry::scope::RUNTIME, env!("CARGO_PKG_VERSION"));
        let answer = pusher
            .take(
                PushRequest {
                    tracer: Some(&tracer),
                    ..request(&http::Method::POST, &headers)
                },
                &sub,
                Some(&socket),
                async { Ok(message_body(&attrs)) },
            )
            .await;
        assert_eq!(answer.status(), 204);
        let sent = process.traceparents();
        let parent = SpanContext::parse_traceparent(sent[i].as_deref().unwrap(), None).unwrap();
        assert_eq!(parent.is_sampled(), sampled, "case {i}");
        assert_eq!(
            recorded.spans().len(),
            if sampled { 2 } else { 0 },
            "case {i}"
        );
    }
}

#[tokio::test]
async fn receipt_reports_refusals_and_only_records_a_handoff_when_attempted() {
    use encore_telemetry::Pipeline;
    use encore_telemetry::semconv::attr;

    let google = Google::start().await;
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("billing.sock");
    let process = Process::start(&socket, Some(Code::Aborted));
    let pusher = google.pusher();
    let sub = sub(Some(PUSHER), Some(AUDIENCE));
    let (pipeline, recorded) = Pipeline::for_test();
    let tracer =
        pipeline.scoped_tracer(encore_telemetry::scope::RUNTIME, env!("CARGO_PKG_VERSION"));
    let headers = http::HeaderMap::new();
    let answer = pusher
        .take(
            PushRequest {
                tracer: Some(&tracer),
                ..request(&http::Method::POST, &headers)
            },
            &sub,
            Some(&socket),
            unread(),
        )
        .await;
    assert_eq!(answer.status(), 401);
    let items = recorded.drain();
    assert_eq!(items.len(), 1);
    assert_eq!(
        int_attr(
            &items[0].span().unwrap().span,
            attr::HTTP_RESPONSE_STATUS_CODE
        ),
        Some(401)
    );
    assert!(process.seen().is_empty());

    let headers = bearer(&google.token(PUSHER, AUDIENCE));
    let answer = pusher
        .take(
            PushRequest {
                tracer: Some(&tracer),
                ..request(&http::Method::POST, &headers)
            },
            &sub,
            Some(&socket),
            async { Ok(BODY.as_bytes().to_vec()) },
        )
        .await;
    assert_eq!(answer.status(), 500);
    let spans = recorded.spans();
    assert_eq!(spans.len(), 2);
    assert_eq!(int_attr(&spans[0], attr::ENCORE_GRPC_STATUS_CODE), Some(10));
    assert_eq!(
        int_attr(&spans[1], attr::HTTP_RESPONSE_STATUS_CODE),
        Some(500)
    );
}

fn message_body(attrs: &[(&str, &str)]) -> Vec<u8> {
    let mut body: serde_json::Value = serde_json::from_str(BODY).unwrap();
    body["message"]["attributes"] =
        serde_json::json!(attrs.iter().copied().collect::<HashMap<_, _>>());
    serde_json::to_vec(&body).unwrap()
}

fn int_attr(span: &encore_telemetry::otlp::trace::v1::Span, key: &str) -> Option<i64> {
    use encore_telemetry::otlp::common::v1::any_value::Value;
    match span
        .attributes
        .iter()
        .find(|kv| kv.key == key)?
        .value
        .as_ref()?
        .value
    {
        Some(Value::IntValue(value)) => Some(value),
        _ => None,
    }
}
