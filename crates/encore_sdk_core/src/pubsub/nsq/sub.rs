use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use encore_nsq::{Consumer, ConsumerConfig, Source};

use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::api::APIResult;
use crate::encore::runtime::v1 as pb;
use crate::pubsub;
use crate::pubsub::Subscription;
use crate::pubsub::backoff::Backoff;
use crate::pubsub::lease::{self, Lease, Leased};
use crate::pubsub::manager::{InFlightGuard, SubHandler};
use crate::pubsub::nsq::topic::EncodedMessage;

pub struct NsqSubscription {
    /// The topic, channel and brokers it receives from: all of them.
    config: ConsumerConfig,
    /// The topic and channel, as logs name the subscription.
    name: String,
    /// How many of a message's deliveries are handled before it is dropped,
    /// when the broker does not count them.
    max_attempts: Option<u32>,
    /// How long a message that failed waits before it is delivered again.
    backoff: Option<Backoff>,
    /// How long a message is touched for at most while its handler runs.
    max_lease: Duration,
    /// How many messages are handled at once, at most. The client shares
    /// them among the brokers connected, telling each its share as it
    /// changes, so a few more can arrive meanwhile: they wait their turn.
    max_concurrency: u32,
}

impl Debug for NsqSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NsqSubscription")
            .field("sources", &self.config.sources)
            .finish()
    }
}

impl NsqSubscription {
    pub(super) fn new(sources: Vec<Source>, cfg: &pb::PubSubSubscription) -> Self {
        assert!(
            encore_nsq::protocol::valid_name(&cfg.topic_cloud_name),
            "topic_cloud_name should be valid NSQ topic name"
        );
        assert!(
            encore_nsq::protocol::valid_name(&cfg.subscription_cloud_name),
            "subscription_cloud_name should be valid NSQ channel name"
        );

        // However many messages are in flight, an ordered topic's are handled
        // in order: the local broker hands out a key's next message only once
        // the last is finished. With several brokers, the messages in flight
        // are shared among those connected.
        let max_concurrency = pubsub::max_concurrency(cfg);
        let config = ConsumerConfig {
            topic: cfg.topic_cloud_name.clone(),
            channel: cfg.subscription_cloud_name.clone(),
            max_in_flight: max_concurrency,
            sources,
        };

        // The local broker counts attempts, and dead-letters a message whose
        // attempts are used up as it fails. An nsqd does not, and a
        // subscription to one has no retry policy: its messages get 3.
        let max_attempts = cfg.retry_policy.is_none().then_some(3);

        // Without a retry policy, [`default_requeue_delay`].
        let backoff = cfg.retry_policy.as_ref().map(|policy| {
            let Backoff { min, max } = Backoff::new(Some(policy));
            Backoff {
                min: min.min(MAX_REQUEUE_DELAY),
                max: max.min(MAX_REQUEUE_DELAY),
            }
        });

        NsqSubscription {
            name: format!("{}/{}", cfg.topic_cloud_name, cfg.subscription_cloud_name),
            config,
            max_attempts,
            backoff,
            max_lease: lease::max_lease(cfg),
            max_concurrency,
        }
    }
}

impl Subscription for NsqSubscription {
    fn subscribe(
        &self,
        handler: Arc<SubHandler>,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = APIResult<()>> + Send + 'static>> {
        let name = self.name.clone();
        let mut consumer =
            Consumer::new(self.config.clone()).expect("names checked in NsqSubscription::new");
        let max_attempts = self.max_attempts;
        let backoff = self.backoff;
        let max_lease = self.max_lease;
        let turns = Arc::new(Semaphore::new(self.max_concurrency as usize));

        Box::pin(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => {
                        // A message waiting its turn is not handled: it is
                        // taken back.
                        turns.close();
                        // Wait for in-flight handlers to finish ack/nack
                        // before closing the consumer, which sends their
                        // answers and closes the NSQ connections.
                        handler.drain_in_flight().await;
                        consumer.close().await;
                        return Ok(());
                    }
                    msg = consumer.next() => {
                        // The consumer connects to each broker again by
                        // itself, whatever ended the connection: its messages
                        // end only once it is closed.
                        let Some(msg) = msg else {
                            return Ok(());
                        };
                        // A message past its attempts is dropped: the nsqd
                        // would deliver it forever.
                        if max_attempts.is_some_and(|max| u32::from(msg.attempts) > max) {
                            msg.finish();
                            continue;
                        }

                        // Process the message asynchronously, in flight from
                        // here on: the drain on cancel waits for it, waiting
                        // its turn or handled.
                        let place = Place {
                            turns: turns.clone(),
                            cancel: cancel.clone(),
                            _tracked: handler.track(),
                        };
                        let h = handler.clone();
                        let name = name.clone();
                        tokio::spawn(process_message(
                            msg,
                            h,
                            name,
                            backoff,
                            max_lease,
                            place,
                        ));
                    }
                }
            }
        })
    }
}

/// The longest delay an nsqd takes a message back with, by default.
const MAX_REQUEUE_DELAY: Duration = Duration::from_secs(60 * 60);

/// How long a message that failed waits before it is delivered again,
/// without a retry policy: 90 seconds for each attempt, up to 15 minutes, as
/// the NSQ client before had it.
fn default_requeue_delay(attempt: u16) -> Duration {
    (Duration::from_secs(90) * u32::from(attempt)).min(Duration::from_secs(15 * 60))
}

/// A received message's place in line for a handler. It is in flight until
/// it is dropped, once the message is finished or taken back.
struct Place {
    turns: Arc<Semaphore>,
    cancel: CancellationToken,
    _tracked: InFlightGuard,
}

async fn process_message(
    msg: encore_nsq::Message,
    handler: Arc<SubHandler>,
    name: String,
    backoff: Option<Backoff>,
    max_lease: Duration,
    place: Place,
) {
    let received = tokio::time::Instant::now();
    let body = msg.body.clone();
    let id = String::from_utf8_lossy(&msg.id.0).into_owned();
    let timestamp = u64::try_from(msg.timestamp).unwrap_or_default();
    let attempt = msg.attempts;

    let lease = Lease::keep(
        NsqLease(msg),
        format!("a message of {name}"),
        received,
        max_lease,
    );
    // Touched while it waits its turn, too. Once the subscription stops, its
    // turn does not come.
    let handled = match place.turns.acquire_owned().await {
        Ok(_turn) if !place.cancel.is_cancelled() => {
            handle_message(body, id, timestamp, attempt, handler).await
        }
        _ => false,
    };

    let Some(NsqLease(msg)) = lease.release().await else {
        // The broker requeues the message once its timeout runs out.
        tracing::error!("keeping an NSQ message's lease failed, so it is delivered again later");
        return;
    };
    if handled {
        msg.finish();
    } else {
        msg.requeue(match backoff {
            Some(backoff) => backoff.after(u32::from(attempt)),
            None => default_requeue_delay(attempt),
        });
    }
}

/// An NSQ message being handled, touched meanwhile. A touch gives it the
/// broker's message timeout again, 60 seconds as [`lease::LEASE_PERIOD`]
/// is, whatever is left of its lease.
struct NsqLease(encore_nsq::Message);

impl Leased for NsqLease {
    async fn extend(&mut self, _period: Duration) -> Result<()> {
        self.0.touch();
        Ok(())
    }
}

/// Hands the message to `handler`: whether it was handled. The core logs
/// the handler's failure; one to decode the message is logged here.
async fn handle_message(
    body: bytes::Bytes,
    id: String,
    timestamp: u64,
    attempt: u16,
    handler: Arc<SubHandler>,
) -> bool {
    let msg = match decode_message(&body, id, timestamp, attempt) {
        Ok(msg) => msg,
        Err(err) => {
            tracing::error!("cannot handle an NSQ message, requeueing it: {err:#}");
            return false;
        }
    };
    handler.handle_message(msg).await.is_ok()
}

/// The message `body` is: Encore's envelope, as Encore's publishers write
/// it, or else a message something else published to an NSQ the topic is
/// remapped to, which is all body, with no attributes or ordering key, and
/// `nsq_id`, the broker's id for it, as its id.
fn decode_message(
    body: &[u8],
    nsq_id: String,
    timestamp: u64,
    attempt: u16,
) -> Result<pubsub::Message> {
    let publish_time = nano_timestamp(timestamp).context("invalid NSQ publish timestamp")?;
    let (id, ordering_key, data) = match serde_json::from_slice::<EncodedMessage>(body) {
        Ok(encoded) => {
            let raw_body = encoded.raw_body()?;
            (
                encoded.id,
                encoded.ordering_key,
                pubsub::MessageData {
                    attrs: encoded.attrs,
                    raw_body,
                },
            )
        }
        Err(_) => (
            nsq_id,
            None,
            pubsub::MessageData {
                attrs: Default::default(),
                raw_body: body.to_vec(),
            },
        ),
    };
    Ok(pubsub::Message {
        id,
        publish_time,
        attempt: attempt as u32,
        ordering_key,
        data,
    })
}

fn nano_timestamp(mut nsec: u64) -> Option<chrono::DateTime<chrono::Utc>> {
    // From Go's time.Unix.
    let mut sec: i64 = 0;
    if nsec >= 1_000_000_000 {
        let n = nsec / 1_000_000_000;
        sec += n as i64;
        nsec -= n * 1_000_000_000;
    }
    chrono::DateTime::from_timestamp(sec, nsec as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::sync::mpsc;

    use crate::api;
    use crate::pubsub::{Manager, Message, SubName, SubscriptionHandler};
    use crate::telemetry::{self, SpanContext};

    /// An nsqd that refuses the first `refused` handshakes, a fatal error
    /// the client gives up on, and then delivers one message to the
    /// subscriber that connects. Each connection is counted in `accepted`.
    async fn fake_nsqd(refused: usize, accepted: Arc<AtomicUsize>) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let n = accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(serve(stream, n < refused));
            }
        });
        addr
    }

    async fn serve(stream: tokio::net::TcpStream, refuse: bool) {
        let frame = |kind: i32, data: &[u8]| {
            let mut out = ((4 + data.len()) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(&kind.to_be_bytes());
            out.extend_from_slice(data);
            out
        };
        let (rd, mut wr) = stream.into_split();
        let mut rd = BufReader::new(rd);
        let mut magic = [0u8; 4];
        if rd.read_exact(&mut magic).await.is_err() {
            return;
        }
        let mut delivered = false;
        loop {
            let mut line = String::new();
            if rd.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let command = line.split_whitespace().next().unwrap_or_default();
            let reply = match command {
                "IDENTIFY" => {
                    let Ok(size) = rd.read_u32().await else {
                        return;
                    };
                    let mut body = vec![0u8; size as usize];
                    if rd.read_exact(&mut body).await.is_err() {
                        return;
                    }
                    if refuse {
                        frame(1, b"E_INVALID")
                    } else {
                        frame(0, br#"{"max_rdy_count":2500,"version":"1.2.1","max_msg_timeout":900000,"msg_timeout":60000,"tls_v1":false,"deflate":false,"deflate_level":0,"max_deflate_level":6,"snappy":false,"sample_rate":0,"auth_required":false,"output_buffer_size":16384,"output_buffer_timeout":250}"#)
                    }
                }
                "SUB" => frame(0, b"OK"),
                "RDY" if !delivered => {
                    delivered = true;
                    let body = br#"{"id":"m1","attrs":{},"body":{"n":1}}"#;
                    let mut data = 1_700_000_000_000_000_000u64.to_be_bytes().to_vec();
                    data.extend_from_slice(&1u16.to_be_bytes());
                    data.extend_from_slice(b"0123456789abcdef");
                    data.extend_from_slice(body);
                    frame(2, &data)
                }
                _ => continue,
            };
            if wr.write_all(&reply).await.is_err() {
                return;
            }
        }
    }

    #[derive(Debug)]
    struct Handler(mpsc::UnboundedSender<String>);

    impl SubscriptionHandler for Handler {
        fn handle_message(
            &self,
            msg: Arc<Message>,
            _span_ctx: SpanContext,
        ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>> {
            _ = self.0.send(msg.id.clone());
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn a_subscription_the_broker_refuses_connects_again() {
        let accepted = Arc::new(AtomicUsize::new(0));
        let addr = fake_nsqd(2, accepted.clone()).await;
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let manager = Manager::new_for_test(
            pipeline,
            vec![pb::PubSubCluster {
                rid: "pubsub-cluster:local".into(),
                topics: vec![pb::PubSubTopic {
                    rid: "topic:orders".into(),
                    encore_name: "orders".into(),
                    cloud_name: "orders".into(),
                    ..Default::default()
                }],
                subscriptions: vec![pb::PubSubSubscription {
                    rid: "sub:ship".into(),
                    topic_encore_name: "orders".into(),
                    subscription_encore_name: "ship".into(),
                    topic_cloud_name: "orders".into(),
                    subscription_cloud_name: "ship".into(),
                    service_name: "svc".into(),
                    ..Default::default()
                }],
                provider: Some(pb::pub_sub_cluster::Provider::Nsq(
                    pb::pub_sub_cluster::Nsq {
                        hosts: vec![addr.to_string()],
                    },
                )),
            }],
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
            None,
            None,
        );
        let sub = manager
            .subscription(SubName {
                topic: "orders".into(),
                subscription: "ship".into(),
            })
            .unwrap();
        let (tx, mut handled) = mpsc::unbounded_channel();
        let subscribing = tokio::spawn(async move { sub.subscribe(Arc::new(Handler(tx))).await });

        // The consumer connects again after each refused handshake, and
        // gets the message.
        let id = tokio::time::timeout(Duration::from_secs(10), handled.recv())
            .await
            .expect("the message, once the broker took the connection")
            .unwrap();
        assert_eq!(id, "m1");
        assert_eq!(accepted.load(Ordering::SeqCst), 3);

        manager.cancel_token().cancel();
        tokio::time::timeout(Duration::from_secs(5), subscribing)
            .await
            .expect("the subscription ends once cancelled")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn a_subscriber_gets_the_body_as_it_was_published() {
        for raw in [
            &b"\x08\x96\x01"[..],
            b"plain bytes",
            b"",
            b" {\"a\": 1}\n",
            br#"{"n":123456789012345678901234567890,"b":1,"a":2}"#,
            b"{\n  \"a\": [1, 2.50]\n}",
            b"null",
        ] {
            let encoded = EncodedMessage::new_for_data(
                pubsub::MessageData {
                    attrs: Default::default(),
                    raw_body: raw.to_vec(),
                },
                None,
            );
            let body = serde_json::to_vec(&encoded).unwrap();
            let msg = decode_message(&body, String::new(), 1_700_000_000_000_000_000, 1).unwrap();
            assert_eq!(msg.data.raw_body, raw, "{:?}", String::from_utf8_lossy(raw));
        }

        // A message queued by an older publisher, or by the dashboard, is
        // read as it was.
        let old = br#"{"id":"x","attrs":{},"body":{"orderId":42}}"#;
        let msg = decode_message(old, String::new(), 1_700_000_000_000_000_000, 1).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&msg.data.raw_body).unwrap();
        assert_eq!(body, serde_json::json!({ "orderId": 42 }));
        let old = br#"{"id":"x","attrs":{},"body":null}"#;
        let msg = decode_message(old, String::new(), 1_700_000_000_000_000_000, 1).unwrap();
        assert_eq!(msg.data.raw_body, b"null");
    }

    /// A message something other than Encore published, to an NSQ a topic
    /// is remapped to, is all body, with the broker's id.
    #[test]
    fn a_message_that_isnt_encores_envelope_is_all_body() {
        for body in [
            &br#"{"orderId":42}"#[..],
            br#"{"id":"x","body":{}}"#,
            b"plain text",
            b"\xff\x00",
        ] {
            let msg = decode_message(
                body,
                "0a1b2c3d4e5f6a7b".to_string(),
                1_700_000_000_000_000_000,
                2,
            )
            .unwrap();
            assert_eq!(msg.id, "0a1b2c3d4e5f6a7b");
            assert_eq!(msg.data.raw_body, body);
            assert!(msg.data.attrs.is_empty());
            assert_eq!(msg.ordering_key, None);
            assert_eq!(msg.attempt, 2);
        }
    }
}
