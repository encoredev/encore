use std::sync::Arc;

use encore_nsq::Source;

use crate::encore::runtime::v1 as pb;
use crate::pubsub;
use crate::pubsub::nsq::sub::NsqSubscription;
use crate::pubsub::nsq::topic::NsqTopic;

mod sub;
mod topic;

#[derive(Debug)]
pub struct Cluster {
    /// Where the NSQ brokers are: an nsqd's address each, `host:port`, or an
    /// nsqlookupd's, `http://host:port`, as in v1; or the local broker
    /// alone. A topic publishes to any of them, and a subscription receives
    /// from all.
    sources: Vec<Source>,
}

impl Cluster {
    pub fn new(hosts: Vec<String>) -> Self {
        Self {
            sources: hosts.iter().map(|host| Source::parse(host)).collect(),
        }
    }
}

impl pubsub::Cluster for Cluster {
    fn topic(
        &self,
        cfg: &pb::PubSubTopic,
        _publisher_id: xid::Id,
    ) -> Arc<dyn pubsub::Topic + 'static> {
        Arc::new(NsqTopic::new(&self.sources, cfg))
    }

    fn subscription(
        &self,
        cfg: &pb::PubSubSubscription,
    ) -> Arc<dyn pubsub::Subscription + 'static> {
        Arc::new(NsqSubscription::new(self.sources.clone(), cfg))
    }
}

/// The core's publisher and subscriber against the local broker, as an app
/// runs them under `encore run`.
#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use encore_infra_emu::nsq::{Description, Options, Server};

    use super::topic::EncodedMessage;
    use crate::api;
    use crate::encore::runtime::v1 as pb;
    use crate::pubsub::{Manager, Message, SubName, SubscriptionHandler};
    use crate::telemetry::{self, SpanContext};

    const KEYS: [&str; 3] = ["a", "b", "c"];
    const PER_KEY: usize = 8;

    /// What the daemon tells its broker of a message: what the SDK's
    /// envelope says.
    fn describe(body: &[u8]) -> Description {
        match serde_json::from_slice::<EncodedMessage>(body) {
            Ok(m) => Description {
                key: Some(m.id),
                ordering_key: m.ordering_key,
                ..Default::default()
            },
            Err(_) => Description::default(),
        }
    }

    #[derive(Debug, Default)]
    struct Seen {
        /// Every delivery, by key: the message's number, and whether it
        /// was processed.
        deliveries: BTreeMap<String, Vec<(usize, bool)>>,
        /// Handlers running, by key and in all.
        running: HashMap<String, usize>,
        running_all: usize,
        most_running_all: usize,
        /// A key had two handlers at once.
        overlapped: bool,
        /// A handler was handed a message whose ordering key was not its
        /// key.
        wrong_key: bool,
    }

    /// Takes a while over each message, and fails some on their first
    /// attempt.
    #[derive(Debug, Default)]
    struct Handler(Arc<Mutex<Seen>>);

    impl SubscriptionHandler for Handler {
        fn handle_message(
            &self,
            msg: Arc<Message>,
            _span_ctx: SpanContext,
        ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>> {
            let seen = self.0.clone();
            Box::pin(async move {
                let payload: serde_json::Value =
                    serde_json::from_slice(&msg.data.raw_body).unwrap();
                let key = payload["key"].as_str().unwrap().to_string();
                let n = payload["n"].as_u64().unwrap() as usize;
                {
                    let mut seen = seen.lock().unwrap();
                    seen.wrong_key |= msg.ordering_key.as_ref() != Some(&key);
                    let running = seen.running.entry(key.clone()).or_default();
                    *running += 1;
                    seen.overlapped |= *running > 1;
                    seen.running_all += 1;
                    seen.most_running_all = seen.most_running_all.max(seen.running_all);
                }
                tokio::time::sleep(Duration::from_millis(5 + (n % 3) as u64 * 10)).await;
                let ok = !(msg.attempt == 1 && n % 3 == 1);
                let mut seen = seen.lock().unwrap();
                *seen.running.get_mut(&key).unwrap() -= 1;
                seen.running_all -= 1;
                seen.deliveries.entry(key).or_default().push((n, ok));
                if ok {
                    Ok(())
                } else {
                    Err(api::Error::internal(anyhow::anyhow!("not yet")))
                }
            })
        }
    }

    fn cluster(addr: String) -> pb::PubSubCluster {
        cluster_on(vec![addr])
    }

    fn cluster_on(hosts: Vec<String>) -> pb::PubSubCluster {
        let millis = |ms: i64| prost_types::Duration {
            seconds: 0,
            nanos: (ms * 1_000_000) as i32,
        };
        pb::PubSubCluster {
            rid: "pubsub-cluster:local".into(),
            topics: vec![pb::PubSubTopic {
                rid: "topic:orders".into(),
                encore_name: "orders".into(),
                cloud_name: "orders".into(),
                ordered: true,
                ..Default::default()
            }],
            subscriptions: vec![pb::PubSubSubscription {
                rid: "sub:ship".into(),
                topic_encore_name: "orders".into(),
                subscription_encore_name: "ship".into(),
                topic_cloud_name: "orders".into(),
                subscription_cloud_name: "ship".into(),
                service_name: "svc".into(),
                retry_policy: Some(pb::pub_sub_subscription::RetryPolicy {
                    min_backoff: Some(millis(10)),
                    max_backoff: Some(millis(50)),
                    max_attempts: 6,
                }),
                ..Default::default()
            }],
            provider: Some(pb::pub_sub_cluster::Provider::Nsq(
                pb::pub_sub_cluster::Nsq { hosts },
            )),
        }
    }

    #[tokio::test]
    async fn an_ordered_topic_s_messages_are_handled_in_order_for_each_key() {
        let server = Server::start(Options {
            describe: Some(Arc::new(describe)),
            ..Default::default()
        })
        .await
        .unwrap();
        server.nsqd().create_channel("orders", "ship");
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let manager = Manager::new_for_test(
            pipeline,
            vec![cluster(server.endpoint())],
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
            None,
            None,
        );

        // Published one key after another, each key's in order.
        let topic = manager.topic("orders".into()).unwrap();
        for n in 0..PER_KEY {
            for key in KEYS {
                let payload = serde_json::json!({ "key": key, "n": n });
                topic
                    .publish(
                        serde_json::to_vec(&payload).unwrap(),
                        HashMap::new(),
                        Some(key.to_string()),
                    )
                    .await
                    .unwrap();
            }
        }

        // Taken by a subscriber with room for many at once.
        let seen = Arc::new(Mutex::new(Seen::default()));
        let sub = manager
            .subscription(SubName {
                topic: "orders".into(),
                subscription: "ship".into(),
            })
            .unwrap();
        let handler = Arc::new(Handler(seen.clone()));
        let subscribing = tokio::spawn(async move { sub.subscribe(handler).await });
        let processed = || {
            seen.lock()
                .unwrap()
                .deliveries
                .values()
                .flatten()
                .filter(|(_, ok)| *ok)
                .count()
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            while processed() < KEYS.len() * PER_KEY {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("every message processed");
        manager.cancel_token().cancel();
        let _ = subscribing.await;

        let seen = seen.lock().unwrap();
        assert!(!seen.overlapped, "a key had two messages in flight at once");
        assert!(!seen.wrong_key, "a message carries its ordering key");
        assert!(seen.most_running_all > 1, "keys are handled side by side");
        for (key, deliveries) in &seen.deliveries {
            // Each message is handled, failed ones again, before the next.
            let numbers: Vec<usize> = deliveries.iter().map(|(n, _)| *n).collect();
            assert!(
                numbers.windows(2).all(|w| w[0] <= w[1]),
                "{key}: {deliveries:?}"
            );
            let processed: Vec<usize> = deliveries
                .iter()
                .filter(|(_, ok)| *ok)
                .map(|(n, _)| *n)
                .collect();
            assert_eq!(processed, (0..PER_KEY).collect::<Vec<_>>(), "{key}");
            assert!(deliveries.iter().any(|(_, ok)| !ok), "{key}: some failed");
        }
    }

    /// Counts its deliveries, and takes `0` over each.
    #[derive(Debug)]
    struct Slow(Duration, Arc<Mutex<u32>>);

    impl SubscriptionHandler for Slow {
        fn handle_message(
            &self,
            _msg: Arc<Message>,
            _span_ctx: SpanContext,
        ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>> {
            let (took, deliveries) = (self.0, self.1.clone());
            Box::pin(async move {
                *deliveries.lock().unwrap() += 1;
                tokio::time::sleep(took).await;
                Ok(())
            })
        }
    }

    /// A handler running for minutes, past the broker's 60 second message
    /// timeout, keeps its message: it is touched meanwhile, and delivered
    /// once.
    #[tokio::test(start_paused = true)]
    async fn a_message_is_kept_while_a_long_handler_runs() {
        assert_eq!(slow_deliveries(None).await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_renewal_window_allows_redelivery_during_a_slow_handler() {
        assert!(slow_deliveries(Some(Duration::from_secs(90))).await > 1);
    }

    async fn slow_deliveries(max_lease: Option<Duration>) -> u32 {
        // Time moves only as the test advances it: tokio holds off its
        // auto-advance while a blocking task runs, which would otherwise
        // jump past the broker's timeout while a touch is still on its way.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let hold = tokio::task::spawn_blocking(move || {
            let _ = held.recv();
        });

        let server = Server::start(Options {
            describe: Some(Arc::new(describe)),
            ..Default::default()
        })
        .await
        .unwrap();
        server.nsqd().create_channel("orders", "ship");
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let mut cluster = cluster(server.endpoint());
        cluster.subscriptions[0].max_lease_duration = max_lease.map(|d| d.try_into().unwrap());
        let manager = Manager::new_for_test(
            pipeline,
            vec![cluster],
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
            None,
            None,
        );
        let topic = manager.topic("orders".into()).unwrap();
        let payload = serde_json::json!({ "key": "a", "n": 0 });
        topic
            .publish(
                serde_json::to_vec(&payload).unwrap(),
                HashMap::new(),
                Some("a".to_string()),
            )
            .await
            .unwrap();

        let deliveries = Arc::new(Mutex::new(0));
        let sub = manager
            .subscription(SubName {
                topic: "orders".into(),
                subscription: "ship".into(),
            })
            .unwrap();
        let handler = Arc::new(Slow(Duration::from_secs(200), deliveries.clone()));
        let subscribing = tokio::spawn(async move { sub.subscribe(handler).await });

        // Long enough for a redelivery, had the lease run out at 60s: in
        // steps, each followed by a moment of real time for what the step
        // set off to reach the broker and the client.
        for _ in 0..80 {
            tokio::time::advance(Duration::from_secs(5)).await;
            tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(20)))
                .await
                .unwrap();
        }
        let count = *deliveries.lock().unwrap();

        drop(release);
        hold.await.unwrap();
        manager.cancel_token().cancel();
        let _ = subscribing.await;
        count
    }

    /// With several brokers, a topic publishes to those up in turn, and a
    /// subscription receives from all of them.
    #[tokio::test]
    async fn messages_published_to_several_brokers_all_reach_the_subscriber() {
        let mut servers = Vec::new();
        for _ in 0..2 {
            let server = Server::start(Options {
                describe: Some(Arc::new(describe)),
                ..Default::default()
            })
            .await
            .unwrap();
            server.nsqd().create_channel("orders", "ship");
            servers.push(server);
        }
        let down = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().to_string()
        };
        let mut cfg = cluster_on(vec![servers[0].endpoint(), down, servers[1].endpoint()]);
        cfg.topics[0].ordered = false;
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let manager = Manager::new_for_test(
            pipeline,
            vec![cfg],
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
            None,
            None,
        );
        let topic = manager.topic("orders".into()).unwrap();
        const MESSAGES: u32 = 10;
        for n in 0..MESSAGES {
            let payload = serde_json::json!({ "key": "a", "n": n });
            tokio::time::timeout(
                Duration::from_secs(10),
                topic.publish(serde_json::to_vec(&payload).unwrap(), HashMap::new(), None),
            )
            .await
            .expect("published")
            .unwrap();
        }

        let deliveries = Arc::new(Mutex::new(0));
        let sub = manager
            .subscription(SubName {
                topic: "orders".into(),
                subscription: "ship".into(),
            })
            .unwrap();
        let handler = Arc::new(Slow(Duration::ZERO, deliveries.clone()));
        let subscribing = tokio::spawn(async move { sub.subscribe(handler).await });
        tokio::time::timeout(Duration::from_secs(30), async {
            while *deliveries.lock().unwrap() < MESSAGES {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("every message delivered");
        manager.cancel_token().cancel();
        let _ = subscribing.await;
        assert_eq!(*deliveries.lock().unwrap(), MESSAGES);
    }

    /// The client lets each broker deliver at least one message, whatever
    /// the subscription's concurrency: it holds anyway.
    #[tokio::test]
    async fn a_subscription_s_concurrency_holds_across_brokers() {
        let mut servers = Vec::new();
        let mut hosts = Vec::new();
        for _ in 0..2 {
            let server = Server::start(Options {
                describe: Some(Arc::new(describe)),
                ..Default::default()
            })
            .await
            .unwrap();
            server.nsqd().create_channel("orders", "ship");
            hosts.push(server.endpoint());
            servers.push(server);
        }
        let mut cfg = cluster_on(hosts);
        cfg.topics[0].ordered = false;
        cfg.subscriptions[0].max_concurrency = Some(1);
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let manager = Manager::new_for_test(
            pipeline,
            vec![cfg],
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
            None,
            None,
        );
        let topic = manager.topic("orders".into()).unwrap();
        for n in 0..PER_KEY {
            for key in KEYS {
                let payload = serde_json::json!({ "key": key, "n": n });
                topic
                    .publish(serde_json::to_vec(&payload).unwrap(), HashMap::new(), None)
                    .await
                    .unwrap();
            }
        }

        let seen = Arc::new(Mutex::new(Seen::default()));
        let sub = manager
            .subscription(SubName {
                topic: "orders".into(),
                subscription: "ship".into(),
            })
            .unwrap();
        let handler = Arc::new(Handler(seen.clone()));
        let subscribing = tokio::spawn(async move { sub.subscribe(handler).await });
        let processed = || {
            seen.lock()
                .unwrap()
                .deliveries
                .values()
                .flatten()
                .filter(|(_, ok)| *ok)
                .count()
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            while processed() < KEYS.len() * PER_KEY {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("every message processed");
        manager.cancel_token().cancel();
        let _ = subscribing.await;
        assert_eq!(seen.lock().unwrap().most_running_all, 1);
    }

    /// A message waiting its turn when the subscription stops is not
    /// handled.
    #[tokio::test]
    async fn a_message_waiting_its_turn_is_not_handled_once_the_subscription_stops() {
        let mut servers = Vec::new();
        for _ in 0..2 {
            let server = Server::start(Options {
                describe: Some(Arc::new(describe)),
                ..Default::default()
            })
            .await
            .unwrap();
            server.nsqd().create_channel("orders", "ship");
            servers.push(server);
        }
        let mut cfg = cluster_on(servers.iter().map(|s| s.endpoint()).collect());
        cfg.topics[0].ordered = false;
        cfg.subscriptions[0].max_concurrency = Some(1);
        // One message on each broker: both are delivered, one waits.
        for server in &servers {
            use crate::pubsub::Topic as _;
            super::topic::NsqTopic::new(
                &[encore_nsq::Source::Nsqd(server.endpoint())],
                &cfg.topics[0],
            )
            .publish(
                crate::pubsub::MessageData {
                    attrs: HashMap::new(),
                    raw_body: br#"{"key":"a","n":0}"#.to_vec(),
                },
                None,
            )
            .await
            .unwrap();
        }
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let manager = Manager::new_for_test(
            pipeline,
            vec![cfg],
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
            None,
            None,
        );
        let deliveries = Arc::new(Mutex::new(0));
        let sub = manager
            .subscription(SubName {
                topic: "orders".into(),
                subscription: "ship".into(),
            })
            .unwrap();
        let handler = Arc::new(Slow(Duration::from_millis(500), deliveries.clone()));
        let subscribing = tokio::spawn(async move { sub.subscribe(handler).await });
        tokio::time::timeout(Duration::from_secs(10), async {
            while *deliveries.lock().unwrap() == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a message handled");
        // Long enough for the other to arrive and wait.
        tokio::time::sleep(Duration::from_millis(200)).await;
        manager.cancel_token().cancel();
        let _ = subscribing.await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(*deliveries.lock().unwrap(), 1);
    }

    #[derive(Debug, Default)]
    struct Failing(Mutex<Vec<u32>>);

    impl SubscriptionHandler for Failing {
        fn handle_message(
            &self,
            msg: Arc<Message>,
            _span_ctx: SpanContext,
        ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>> {
            self.0.lock().unwrap().push(msg.attempt);
            Box::pin(async { Err(api::Error::internal(anyhow::anyhow!("no"))) })
        }
    }

    /// The attempts a message that always fails is handled on, and the
    /// deliveries it has had once it is a dead letter, when the subscription
    /// declares 3 attempts and the broker allows `broker`.
    async fn attempts_until_dead(broker: u32) -> (Vec<u32>, u16) {
        let server = Server::start(Options {
            describe: Some(Arc::new(describe)),
            ..Default::default()
        })
        .await
        .unwrap();
        server.nsqd().configure_channel(
            "orders",
            "ship",
            encore_infra_emu::nsq::ChannelConfig {
                max_attempts: Some(broker),
                ..Default::default()
            },
        );
        let mut cluster = cluster(server.endpoint());
        cluster.subscriptions[0]
            .retry_policy
            .as_mut()
            .unwrap()
            .max_attempts = 3;
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let manager = Manager::new_for_test(
            pipeline,
            vec![cluster],
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
            None,
            None,
        );
        manager
            .topic("orders".into())
            .unwrap()
            .publish(
                serde_json::to_vec(&serde_json::json!({ "key": "a", "n": 0 })).unwrap(),
                HashMap::new(),
                Some("a".to_string()),
            )
            .await
            .unwrap();
        let sub = manager
            .subscription(SubName {
                topic: "orders".into(),
                subscription: "ship".into(),
            })
            .unwrap();
        let handler = Arc::new(Failing::default());
        let subscribing = tokio::spawn({
            let handler = handler.clone();
            async move { sub.subscribe(handler).await }
        });
        let dead = vec![encore_infra_emu::nsq::DeliveryState::Dead];
        let deliveries = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let page = server
                    .nsqd()
                    .queue("orders", "ship", dead.clone(), 0, 1)
                    .await
                    .unwrap();
                if let Some(msg) = page.messages.first() {
                    return msg.attempts;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the message is a dead letter");
        manager.cancel_token().cancel();
        let _ = subscribing.await;
        let handled = handler.0.lock().unwrap().clone();
        (handled, deliveries)
    }

    #[tokio::test]
    async fn a_message_is_handled_each_time_the_broker_delivers_it() {
        assert_eq!(attempts_until_dead(3).await, (vec![1, 2, 3], 3));
        // How often that is, is the broker's to say: a delivery past the
        // declared attempts is handled, not dropped or refused, as the count
        // has deliveries that were never handled in it.
        assert_eq!(attempts_until_dead(5).await, (vec![1, 2, 3, 4, 5], 5));
    }

    #[derive(Debug, Default)]
    struct SamplingHandler(Mutex<Vec<(u32, SpanContext)>>);

    impl SubscriptionHandler for SamplingHandler {
        fn handle_message(
            &self,
            msg: Arc<Message>,
            ctx: SpanContext,
        ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>> {
            self.0.lock().unwrap().push((msg.attempt, ctx));
            Box::pin(async move {
                if msg.attempt == 1 {
                    Err(api::Error::internal(anyhow::anyhow!("retry")))
                } else {
                    Ok(())
                }
            })
        }
    }

    #[tokio::test]
    async fn publisher_sampling_pull_unsampled() {
        check_pull_sampling(&[(Some("00"), Some(0)), (Some("02"), Some(0))]).await;
    }

    #[tokio::test]
    async fn publisher_sampling_pull_sampled() {
        check_pull_sampling(&[(Some("01"), Some(1)), (Some("03"), Some(1))]).await;
    }

    #[tokio::test]
    async fn publisher_sampling_pull_fallback() {
        check_pull_sampling(&[(None, None), (Some("malformed"), None)]).await;
    }

    async fn check_pull_sampling(cases: &[(Option<&str>, Option<u8>)]) {
        use crate::pubsub::{MessageData, Process, Topic as _};
        use crate::telemetry::{SpanContextExt as _, testing::parent_id};
        use encore_runtimecfg::sampling::{
            Head, SamplingRule, sampling_rule::PubSubSubscription, sampling_rule::Scope,
        };
        for scope in [
            None,
            Some(Scope::Topic("orders".into())),
            Some(Scope::PubsubSubscription(PubSubSubscription {
                topic: "orders".into(),
                subscription: "ship".into(),
            })),
        ] {
            for &(flags, inherited) in cases {
                let parent = flags.map(|flags| {
                    if flags == "malformed" {
                        flags.to_string()
                    } else {
                        format!("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-{flags}")
                    }
                });
                for (ratio, attribute) in [1.0, 0.0].into_iter().flat_map(|ratio| {
                    [
                        None,
                        Some(("encore_force_trace", "true")),
                        Some(("encore_force_trace", "false")),
                        Some(("encore_force_trace", "TRUE")),
                        Some(("encore_force_sample", "true")),
                    ]
                    .map(|attribute| (ratio, attribute))
                }) {
                    let sampled = if attribute == Some(("encore_force_trace", "true")) {
                        1
                    } else {
                        inherited.unwrap_or(if ratio == 1.0 { 1 } else { 0 })
                    };
                    let server = Server::start(Options {
                        describe: Some(Arc::new(describe)),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                    server.nsqd().create_channel("orders", "ship");
                    let sampler = telemetry::HeadSampler::from_proto(
                        &Head {
                            ratio: Some(if scope.is_some() { 1.0 - ratio } else { ratio }),
                            rules: {
                                let mut rules = Vec::new();
                                if let Some(scope) = scope.clone() {
                                    if matches!(scope, Scope::PubsubSubscription(_)) {
                                        rules.push(SamplingRule {
                                            rate: 1.0 - ratio,
                                            scope: Some(Scope::Topic("orders".into())),
                                        });
                                    }
                                    rules.push(SamplingRule {
                                        rate: ratio,
                                        scope: Some(scope),
                                    });
                                }
                                rules
                            },
                        },
                        |err| panic!("{err}"),
                    )
                    .unwrap();
                    let (pipeline, exporter) =
                        telemetry::Pipeline::for_test_with_head_ratio(sampler);
                    let mut cfg = cluster(server.endpoint());
                    cfg.subscriptions[0].worker = Some("indexer".into());
                    let producer = super::topic::NsqTopic::new(
                        &[encore_nsq::Source::Nsqd(server.endpoint())],
                        &cfg.topics[0],
                    );
                    let mut attrs: HashMap<String, String> =
                        HashMap::from([("encore_tracestate".into(), "vendor=abc".into())]);
                    if let Some(parent) = &parent {
                        attrs.insert("encore_traceparent".into(), parent.clone());
                    }
                    if let Some((key, value)) = attribute {
                        attrs.insert(key.into(), value.into());
                    }
                    let publisher = attrs
                        .get("encore_traceparent")
                        .and_then(|p| SpanContext::parse_traceparent(p, Some("vendor=abc")));
                    producer
                        .publish(
                            MessageData {
                                attrs,
                                raw_body: br#"{"user":"ada","n":1}"#.to_vec(),
                            },
                            Some("a".into()),
                        )
                        .await
                        .unwrap();
                    let manager = Manager::new_for_test(
                        pipeline,
                        vec![cfg],
                        None,
                        crate::resolver::InstanceStrategy::SharedDefault,
                        Some(Process {
                            service: "svc".into(),
                            worker: Some("indexer".into()),
                        }),
                        None,
                    );
                    let handler = Arc::new(SamplingHandler::default());
                    let sub = manager
                        .subscription(SubName {
                            topic: "orders".into(),
                            subscription: "ship".into(),
                        })
                        .unwrap();
                    let h = handler.clone();
                    let subscribing = tokio::spawn(async move { sub.subscribe(h).await });
                    tokio::time::timeout(Duration::from_secs(10), async {
                        while handler.0.lock().unwrap().len() < 2 {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("failed message redelivered");
                    manager.cancel_token().cancel();
                    let _ = subscribing.await;
                    manager.drain().await;
                    let contexts = handler.0.lock().unwrap();
                    assert_eq!(contexts.len(), 2);
                    assert_eq!((contexts[0].0, contexts[1].0), (1, 2));
                    for (_, ctx) in contexts.iter() {
                        assert_eq!(
                            ctx.trace_flags().to_u8(),
                            sampled,
                            "scope={scope:?} ratio={ratio} parent={parent:?} attribute={attribute:?}"
                        );
                        assert!(ctx.trace_state().header().is_empty());
                        if let Some(publisher) = &publisher {
                            assert_ne!(ctx.trace_id(), publisher.trace_id());
                        }
                    }
                    assert_ne!(contexts[0].1.trace_id(), contexts[1].1.trace_id());
                    let spans = exporter.spans();
                    assert_eq!(spans.len(), 2 * usize::from(sampled == 1));
                    for span in spans {
                        assert_eq!(parent_id(&span), None);
                        assert_eq!(span.links.len(), usize::from(publisher.is_some()));
                        if let Some(publisher) = &publisher {
                            assert_eq!(span.links[0].span_id, publisher.span_id().to_bytes());
                            assert_eq!(span.links[0].trace_id, publisher.trace_id().to_bytes());
                            assert_eq!(
                                span.links[0].flags & 0xff,
                                publisher.trace_flags().to_u8() as u32
                            );
                            assert_eq!(span.links[0].trace_state, "vendor=abc");
                        }
                    }
                }
            }
        }
    }
}
