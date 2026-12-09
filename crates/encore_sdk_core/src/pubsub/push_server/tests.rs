//! The push server against a real socket: a GCP push subscription set up
//! through the manager, as the app sets one up, and a client delivering to it
//! as the gateway does.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use encore_runtimecfg::push::pub_sub_push_client::PubSubPushClient;
use futures::FutureExt;
use tonic::Code;
use tonic::transport::{Channel, Endpoint};

use super::*;
use crate::api;
use crate::encore::runtime::v1 as pb;
use crate::pubsub::{Manager, SubName, SubscriptionHandler};
use crate::telemetry::{self, SpanContext};

const RID: &str = "sub:welcome";

/// A manager whose config has the push subscription `welcome` (`RID`) to
/// `signups`, and the pulled subscription `audit`.
fn manager() -> Manager {
    manager_of(None)
}

/// [`manager`], in the process `process` of `mailer`.
fn manager_of(process: Option<crate::pubsub::Process>) -> Manager {
    manager_with_pipeline(process, telemetry::Pipeline::unexported(1.0))
}

fn manager_with_pipeline(
    process: Option<crate::pubsub::Process>,
    pipeline: telemetry::Pipeline,
) -> Manager {
    Manager::new_for_test(
        pipeline,
        vec![pb::PubSubCluster {
            rid: "cluster".into(),
            topics: vec![pb::PubSubTopic {
                encore_name: "signups".into(),
                ..Default::default()
            }],
            subscriptions: vec![
                pb::PubSubSubscription {
                    rid: RID.into(),
                    topic_encore_name: "signups".into(),
                    subscription_encore_name: "welcome".into(),
                    service_name: "mailer".into(),
                    push_only: true,
                    ..Default::default()
                },
                pb::PubSubSubscription {
                    rid: "sub:audit".into(),
                    topic_encore_name: "signups".into(),
                    subscription_encore_name: "audit".into(),
                    service_name: "mailer".into(),
                    ..Default::default()
                },
            ],
            provider: Some(pb::pub_sub_cluster::Provider::Gcp(
                pb::pub_sub_cluster::GcpPubSub {},
            )),
        }],
        None,
        crate::resolver::InstanceStrategy::SharedDefault,
        process,
        None,
    )
}

/// A handler answering every message with `fail` (as an error) or success,
/// recording what it was given.
struct Answering {
    fail: Option<&'static str>,
    seen: Mutex<Vec<Arc<Message>>>,
    contexts: Mutex<Vec<SpanContext>>,
}

impl std::fmt::Debug for Answering {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Answering")
            .field("fail", &self.fail)
            .finish()
    }
}

impl Answering {
    fn new(fail: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            fail,
            seen: Mutex::default(),
            contexts: Mutex::default(),
        })
    }
}

impl SubscriptionHandler for Answering {
    fn handle_message(
        &self,
        msg: Arc<Message>,
        span_ctx: SpanContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>> {
        self.seen.lock().unwrap().push(msg);
        self.contexts.lock().unwrap().push(span_ctx);
        let result = match self.fail {
            None => Ok(()),
            Some(why) => Err(api::Error::internal(anyhow::anyhow!(why))),
        };
        Box::pin(async move { result })
    }
}

/// Subscribes `handler` to `welcome`, as the app does.
fn subscribe(manager: &Manager, handler: Arc<Answering>) {
    let sub = manager
        .subscription(SubName {
            topic: "signups".into(),
            subscription: "welcome".into(),
        })
        .expect("configured");
    // Subscribing registers the handler; the future runs until the
    // subscriptions stop.
    let _ = sub.subscribe(handler).now_or_never();
}

/// Sets up `welcome` without subscribing to it, as looking it up does.
fn set_up(manager: &Manager) {
    manager
        .subscription(SubName {
            topic: "signups".into(),
            subscription: "welcome".into(),
        })
        .expect("configured");
}

fn socket(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("mailer.sock")
}

/// A client delivering over the socket at `path`, as the gateway does.
async fn client(path: &Path) -> PubSubPushClient<Channel> {
    let path = path.to_path_buf();
    let channel = Endpoint::try_from("http://[::]:0")
        .unwrap()
        .connect_with_connector(tower::service_fn(move |_| {
            let path = path.clone();
            async move {
                let stream = encore_os::ipc::UnixStream::connect(path).await?;
                Ok::<_, io::Error>(hyper_util::rt::TokioIo::new(stream))
            }
        }))
        .await
        .unwrap();
    PubSubPushClient::new(channel)
}

fn delivery(rid: &str) -> DeliverRequest {
    DeliverRequest {
        subscription_rid: rid.into(),
        message_id: "m-1".into(),
        data: br#"{"user":"ada"}"#.to_vec(),
        attributes: HashMap::from([("source".to_string(), "signup-form".to_string())]),
        publish_time: Some(prost_types::Timestamp {
            seconds: 1_700_000_000,
            nanos: 5,
        }),
        delivery_attempt: 3,
        ordering_key: String::new(),
    }
}

async fn serving(manager: &Manager, dir: &tempfile::TempDir) -> PubSubPushClient<Channel> {
    let path = socket(dir);
    manager
        .push_server()
        .serve(path.clone(), &tokio::runtime::Handle::current())
        .unwrap();
    client(&path).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_its_handler_takes_is_acknowledged() {
    let manager = manager();
    let handler = Answering::new(None);
    subscribe(&manager, handler.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut client = serving(&manager, &dir).await;

    client.deliver(delivery(RID)).await.expect("acknowledged");

    let seen = handler.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let msg = &seen[0];
    assert_eq!(msg.id, "m-1");
    assert_eq!(msg.data.raw_body, br#"{"user":"ada"}"#);
    assert_eq!(msg.data.attrs["source"], "signup-form");
    assert_eq!(msg.attempt, 3);
    assert_eq!(msg.publish_time.timestamp(), 1_700_000_000);
    assert_eq!(msg.publish_time.timestamp_subsec_nanos(), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_its_handler_fails_is_not_acknowledged() {
    let manager = manager();
    let handler = Answering::new(Some("the mail server is down"));
    subscribe(&manager, handler.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut client = serving(&manager, &dir).await;

    let mut uncounted = delivery(RID);
    uncounted.delivery_attempt = 0;
    let status = client.deliver(uncounted).await.unwrap_err();
    assert_eq!(status.code(), Code::Aborted, "{status:?}");
    // An uncounted delivery is the first.
    assert_eq!(handler.seen.lock().unwrap()[0].attempt, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subscription_without_a_handler_is_not_ready_and_an_unknown_one_not_found() {
    let manager = manager();
    let dir = tempfile::tempdir().unwrap();
    let mut client = serving(&manager, &dir).await;

    // Configured, but not set up yet.
    let status = client.deliver(delivery(RID)).await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");
    // Set up, but not subscribed to.
    set_up(&manager);
    let status = client.deliver(delivery(RID)).await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable, "{status:?}");

    // Not a push subscription, and not a subscription at all.
    for rid in ["sub:audit", "sub:ghost"] {
        let status = client.deliver(delivery(rid)).await.unwrap_err();
        assert_eq!(status.code(), Code::NotFound, "{rid}: {status:?}");
    }
}

/// `welcome` is consumed by mailer's main process, so its Worker has no
/// push subscription by its rid, whatever handler the Worker's code
/// registers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_push_for_a_subscription_of_another_process_is_not_found() {
    let manager = manager_of(Some(crate::pubsub::Process {
        service: "mailer".into(),
        worker: Some("sender".into()),
    }));
    let handler = Answering::new(None);
    subscribe(&manager, handler.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut client = serving(&manager, &dir).await;

    let mut req = delivery(RID);
    req.attributes.insert(
        "encore_traceparent".into(),
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".into(),
    );
    let status = client.deliver(req).await.unwrap_err();
    assert_eq!(status.code(), Code::NotFound, "{status:?}");
    assert!(handler.seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delivery_without_a_publish_time_is_refused() {
    let manager = manager();
    let handler = Answering::new(None);
    subscribe(&manager, handler.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut client = serving(&manager, &dir).await;

    let mut timeless = delivery(RID);
    timeless.publish_time = None;
    let status = client.deliver(timeless).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument, "{status:?}");
    assert!(handler.seen.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutting_down_refuses_deliveries_and_removes_the_socket() {
    let manager = manager();
    subscribe(&manager, Answering::new(None));
    let dir = tempfile::tempdir().unwrap();
    let mut client = serving(&manager, &dir).await;
    client.deliver(delivery(RID)).await.expect("acknowledged");

    manager.cancel_token().cancel();
    // Refused by the server, or by its connection closing: either way not
    // acknowledged.
    client
        .deliver(delivery(RID))
        .await
        .expect_err("delivered while shutting down");
    for _ in 0..100 {
        if !socket(&dir).exists() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the socket outlived the server");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_socket_is_the_users_alone_and_replaces_a_stale_one() {
    let manager = manager();
    subscribe(&manager, Answering::new(None));
    let dir = tempfile::tempdir().unwrap();
    // What a process that died left.
    drop(encore_os::ipc::UnixListener::bind(socket(&dir)).unwrap());
    assert!(socket(&dir).exists());

    let mut client = serving(&manager, &dir).await;
    client.deliver(delivery(RID)).await.expect("acknowledged");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(socket(&dir))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test]
async fn a_file_that_is_not_a_socket_is_left_alone() {
    let manager = manager();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(socket(&dir), "not a socket").unwrap();

    let err = manager
        .push_server()
        .serve(socket(&dir), &tokio::runtime::Handle::current())
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
    assert_eq!(
        std::fs::read_to_string(socket(&dir)).unwrap(),
        "not a socket"
    );
}

#[tokio::test]
async fn processing_continues_the_handoff_trace_and_links_the_publisher() {
    use crate::telemetry::SpanContextExt as _;
    use crate::telemetry::testing::{find_span, parent_id, span_id, trace_id};

    let (pipeline, recorded) = telemetry::Pipeline::for_test_with_head_ratio(0.0);
    let manager = manager_with_pipeline(None, pipeline);
    let handler = Answering::new(None);
    subscribe(&manager, handler.clone());
    let dir = tempfile::tempdir().unwrap();
    let mut client = serving(&manager, &dir).await;
    let publisher = "00-11111111111111111111111111111111-1111111111111111-01";
    let mut msg = delivery(RID);
    msg.attributes
        .insert("encore_traceparent".into(), publisher.into());
    msg.attributes
        .insert("encore_tracestate".into(), "vendor=abc".into());
    let contexts = [
        "00-22222222222222222222222222222222-2222222222222222-01",
        "00-33333333333333333333333333333333-3333333333333333-00",
        "malformed",
    ];
    for (i, tp) in contexts.iter().enumerate() {
        let mut req = Request::new(msg.clone());
        req.metadata_mut()
            .insert("traceparent", tp.parse().unwrap());
        client.deliver(req).await.expect("acknowledged");
        let actual = &handler.contexts.lock().unwrap()[i];
        let items = recorded.drain();
        let parent = SpanContext::parse_traceparent(tp, None);
        if let Some(parent) = &parent {
            assert_eq!(actual.trace_id(), parent.trace_id());
            assert_eq!(actual.is_sampled(), parent.is_sampled());
        }
        assert_eq!(actual.is_sampled(), i != 1);
        if !actual.is_sampled() {
            assert!(items.is_empty());
            continue;
        }
        let spans = items
            .into_iter()
            .filter_map(|i| i.span().map(|s| s.span.clone()))
            .collect::<Vec<_>>();
        let process = find_span(&spans, "process welcome");
        assert_eq!(
            parent_id(process),
            parent.as_ref().map(SpanContext::span_id)
        );
        assert_eq!(trace_id(process), actual.trace_id());
        assert_eq!(span_id(process), actual.span_id());
        let publisher = SpanContext::parse_traceparent(publisher, None).unwrap();
        assert_ne!(trace_id(process), publisher.trace_id());
        assert_eq!(process.links.len(), 1);
        assert_eq!(process.links[0].trace_id, publisher.trace_id().to_bytes());
        assert_eq!(process.links[0].span_id, publisher.span_id().to_bytes());
        assert_eq!(process.links[0].trace_state, "vendor=abc");
        assert!(process.trace_state.is_empty());
    }
}

#[tokio::test]
async fn publisher_sampling_push_unsampled() {
    check_push_sampling(&[(Some("00"), Some(0)), (Some("02"), Some(0))]).await;
}

#[tokio::test]
async fn publisher_sampling_push_sampled() {
    check_push_sampling(&[(Some("01"), Some(1)), (Some("03"), Some(1))]).await;
}

#[tokio::test]
async fn publisher_sampling_push_fallback() {
    check_push_sampling(&[(None, None), (Some("malformed"), None)]).await;
}

async fn check_push_sampling(cases: &[(Option<&str>, Option<u8>)]) {
    use crate::telemetry::{SpanContextExt as _, testing::parent_id};
    use encore_runtimecfg::sampling::{
        Head, SamplingRule,
        sampling_rule::{PubSubSubscription, Scope},
    };
    for scope in [
        None,
        Some(Scope::Topic("signups".into())),
        Some(Scope::PubsubSubscription(PubSubSubscription {
            topic: "signups".into(),
            subscription: "welcome".into(),
        })),
    ] {
        for ratio in [1.0, 0.0] {
            for &(flags, inherited) in cases {
                let parent = flags.map(|flags| {
                    if flags == "malformed" {
                        flags.to_string()
                    } else {
                        format!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-{flags}")
                    }
                });
                for attribute in [
                    None,
                    Some(("encore_force_trace", "true")),
                    Some(("encore_force_trace", "false")),
                    Some(("encore_force_trace", "TRUE")),
                    Some(("encore_force_sample", "true")),
                ] {
                    let expected = if attribute == Some(("encore_force_trace", "true")) {
                        1
                    } else {
                        inherited.unwrap_or(if ratio == 1.0 { 1 } else { 0 })
                    };
                    let mut rules = Vec::new();
                    if let Some(scope) = scope.clone() {
                        if matches!(scope, Scope::PubsubSubscription(_)) {
                            rules.push(SamplingRule {
                                rate: 1.0 - ratio,
                                scope: Some(Scope::Topic("signups".into())),
                            });
                        }
                        rules.push(SamplingRule {
                            rate: ratio,
                            scope: Some(scope),
                        });
                    }
                    let sampler = telemetry::HeadSampler::from_proto(
                        &Head {
                            ratio: Some(if scope.is_some() { 1.0 - ratio } else { ratio }),
                            rules,
                        },
                        |err| panic!("{err}"),
                    )
                    .unwrap();
                    let (p, exp) = telemetry::Pipeline::for_test_with_head_ratio(sampler);
                    let manager = manager_with_pipeline(None, p);
                    let handler = Answering::new(None);
                    subscribe(&manager, handler.clone());
                    let dir = tempfile::tempdir().unwrap();
                    let mut client = serving(&manager, &dir).await;
                    let mut req = delivery(RID);
                    req.attributes
                        .insert("encore_tracestate".into(), "vendor=abc".into());
                    if let Some(parent) = &parent {
                        req.attributes
                            .insert("encore_traceparent".into(), parent.clone());
                    }
                    if let Some((key, value)) = attribute {
                        req.attributes.insert(key.into(), value.into());
                    }
                    for attempt in [1, 2] {
                        req.delivery_attempt = attempt;
                        client.deliver(req.clone()).await.expect("acknowledged");
                    }
                    let contexts = handler.contexts.lock().unwrap();
                    assert_eq!(contexts.len(), 2);
                    let publisher = parent
                        .as_deref()
                        .and_then(|p| SpanContext::parse_traceparent(p, Some("vendor=abc")));
                    for ctx in contexts.iter() {
                        assert_eq!(
                            ctx.trace_flags().to_u8(),
                            expected,
                            "scope={scope:?} ratio={ratio} parent={parent:?} attribute={attribute:?}"
                        );
                        assert!(ctx.trace_state().header().is_empty());
                        if let Some(publisher) = &publisher {
                            assert_ne!(ctx.trace_id(), publisher.trace_id());
                        }
                    }
                    assert_ne!(contexts[0].trace_id(), contexts[1].trace_id());
                    let spans = exp.spans();
                    assert_eq!(spans.len(), 2 * usize::from(expected == 1));
                    for span in spans {
                        assert_eq!(parent_id(&span), None);
                        assert_eq!(span.links.len(), usize::from(publisher.is_some()));
                        if let Some(publisher) = &publisher {
                            assert_eq!(span.links[0].trace_id, publisher.trace_id().to_bytes());
                            assert_eq!(span.links[0].span_id, publisher.span_id().to_bytes());
                            assert_eq!(
                                span.links[0].flags & 0xff,
                                publisher.trace_flags().to_u8() as u32
                            );
                            assert_eq!(span.links[0].trace_state, "vendor=abc");
                        }
                    }
                    manager.cancel_token().cancel();
                }
            }
        }
    }
}

#[test]
fn a_socket_another_server_took_over_is_left_to_it() {
    let dir = tempfile::tempdir().unwrap();
    // The server that had the socket, stopping on a runtime of its own as
    // a process of its own would.
    let earlier_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let earlier = earlier_rt.block_on(async { manager() });
    let before = earlier_rt.metrics().num_alive_tasks();
    earlier
        .push_server()
        .serve(socket(&dir), earlier_rt.handle())
        .unwrap();

    // A server started at the same path since replaces it.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let later = rt.block_on(async {
        let later = manager();
        subscribe(&later, Answering::new(None));
        later
            .push_server()
            .serve(socket(&dir), &tokio::runtime::Handle::current())
            .unwrap();
        later
    });

    earlier.cancel_token().cancel();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while earlier_rt.metrics().num_alive_tasks() > before {
        assert!(
            std::time::Instant::now() < deadline,
            "the earlier server never stopped"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    // The later one's socket is still there to connect to.
    rt.block_on(async {
        let mut client = client(&socket(&dir)).await;
        client.deliver(delivery(RID)).await.expect("acknowledged");
    });
    drop(later);
}
