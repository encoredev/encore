use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, MissedTickBehavior};
use tokio_nsq::{NSQEvent, NSQProducer, NSQProducerConfig, NSQTopic};

use crate::encore::runtime::v1 as pb;
use crate::pubsub::{MessageData, MessageId, Topic};

/// Limits of a publisher. Tests use shorter ones.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// How long a publish waits, in total, for nsqd to acknowledge the
    /// message, including the time waiting for a healthy connection.
    publish_timeout: Duration,
    /// How long nsqd can go without acknowledging the oldest message on a
    /// healthy connection before the connection is considered stuck and
    /// replaced.
    ack_timeout: Duration,
    /// How many messages can be handed to nsqd without an acknowledgement.
    /// Further messages wait until earlier ones are acknowledged.
    max_unacked: usize,
}

const LIMITS: Limits = Limits {
    publish_timeout: Duration::from_secs(10),
    ack_timeout: Duration::from_secs(5),
    max_unacked: 1024,
};

/// How long to wait before creating a new producer when the previous one
/// has stopped reconnecting on its own.
const RECREATE_DELAY: Duration = Duration::from_secs(1);

/// How many times a message that was never acknowledged is sent again
/// after a reconnect before it is given up on.
const MAX_RESENDS: u32 = 3;

/// A message encoded once, so every nsqd it is sent to gets the same ID.
#[derive(Clone)]
struct Encoded {
    id: MessageId,
    bytes: Vec<u8>,
}

impl Encoded {
    fn new(msg: MessageData) -> Result<Self> {
        let encoded = EncodedMessage::new_for_data(msg);
        let bytes = serde_json::to_vec(&encoded).context("unable to serialize message")?;
        Ok(Self {
            id: encoded.id,
            bytes,
        })
    }
}

struct PublishRequest {
    msg: Encoded,
    /// Whether to wait for the connection when it is down, instead of
    /// failing with `NotConnected` so another nsqd can be tried.
    wait: bool,
    resp: oneshot::Sender<Result<MessageId>>,
}

/// The publisher has no healthy connection and was asked not to wait.
/// The message may have reached nsqd; it is not sent again by this
/// publisher.
#[derive(Debug)]
struct NotConnected;

impl std::fmt::Display for NotConnected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no healthy connection to nsqd")
    }
}

impl std::error::Error for NotConnected {}

/// A message being published.
struct Message {
    msg: Encoded,
    wait: bool,
    /// The caller waiting for the result. `None` once the caller has been
    /// answered.
    resp: Option<oneshot::Sender<Result<MessageId>>>,
    deadline: Instant,
}

impl Message {
    fn respond(&mut self, result: Result<MessageId>) {
        if let Some(resp) = self.resp.take() {
            _ = resp.send(result);
        }
    }
}

/// A message handed to nsqd that has not been acknowledged yet.
struct Unacked {
    msg: Message,
    sent_at: Instant,
    resends: u32,
}

/// Publishes to one or more nsqd instances, with one connection to each.
#[derive(Debug)]
pub struct NsqTopic {
    publishers: Vec<PublisherHandle>,
    next: AtomicUsize,
}

#[derive(Debug)]
struct PublisherHandle {
    tx: mpsc::Sender<PublishRequest>,
    healthy: Arc<AtomicBool>,
}

impl NsqTopic {
    pub(super) fn new(nsqd: &[String], cfg: &pb::PubSubTopic) -> Self {
        let topic =
            NSQTopic::new(&cfg.cloud_name).expect("cloud_name should be valid NSQ topic name");
        let publishers = nsqd
            .iter()
            .map(|addr| {
                let (tx, rx) = mpsc::channel::<PublishRequest>(32);
                let publisher = Publisher::new(addr.clone(), topic.clone(), LIMITS);
                let healthy = publisher.healthy_flag.clone();
                tokio::spawn(publisher.run(rx));
                PublisherHandle { tx, healthy }
            })
            .collect();
        NsqTopic {
            publishers,
            next: AtomicUsize::new(0),
        }
    }

    /// The publishers to try, in order: the ones with a healthy connection
    /// first, then the rest. The starting point rotates on every call to
    /// spread messages across nsqd instances.
    fn order(&self) -> Vec<&PublisherHandle> {
        let n = self.publishers.len();
        if n == 0 {
            return Vec::new();
        }
        let start = self.next.fetch_add(1, Ordering::Relaxed) % n;
        let rotated = (0..n).map(|i| &self.publishers[(start + i) % n]);
        let (mut healthy, unhealthy): (Vec<_>, Vec<_>) =
            rotated.partition(|p| p.healthy.load(Ordering::Relaxed));
        healthy.extend(unhealthy);
        healthy
    }
}

async fn send(tx: &mpsc::Sender<PublishRequest>, msg: Encoded, wait: bool) -> Result<MessageId> {
    let (resp_tx, resp_rx) = oneshot::channel::<Result<MessageId>>();
    let req = PublishRequest {
        msg,
        wait,
        resp: resp_tx,
    };
    tx.send(req).await.context("failed to send message")?;
    resp_rx.await.context("failed to receive response")?
}

/// Publishes messages on a single nsqd connection.
///
/// The connection reconnects on its own after I/O errors, but stops for good
/// after other errors (such as a fatal protocol error), in which case a new
/// producer is created. A connection that stays healthy but stops
/// acknowledging messages is replaced as well.
///
/// nsqd acknowledges each published message, in order, on the connection that
/// carried it, and a publish succeeds only once its message is acknowledged.
/// Messages still unacknowledged when the connection comes back (written to a
/// connection that dropped, or never written at all) are sent again with the
/// same ID, so a message can be delivered more than once but is not lost
/// after the caller was told it was published. A publish that is not
/// acknowledged within `publish_timeout` fails; its message may still be
/// delivered if it reached nsqd, but it is not sent again.
///
/// Requests that must not wait fail with `NotConnected` as soon as the
/// connection is down, including the ones already sent and not yet
/// acknowledged, so the caller can try another nsqd with the same message.
struct Publisher {
    addr: String,
    topic: Arc<NSQTopic>,
    limits: Limits,
    producer: NSQProducer,
    healthy: bool,
    /// Mirrors `healthy` for `NsqTopic` to pick a publisher.
    healthy_flag: Arc<AtomicBool>,
    /// Messages not handed to nsqd yet, in arrival order.
    waiting: VecDeque<Message>,
    /// Messages handed to nsqd, in the order they were sent.
    unacked: VecDeque<Unacked>,
}

impl Publisher {
    fn new(addr: String, topic: Arc<NSQTopic>, limits: Limits) -> Self {
        let producer = NSQProducerConfig::new(addr.clone()).build();
        Self {
            addr,
            topic,
            limits,
            producer,
            healthy: false,
            healthy_flag: Arc::new(AtomicBool::new(false)),
            waiting: VecDeque::new(),
            unacked: VecDeque::new(),
        }
    }

    async fn run(mut self, mut rx: mpsc::Receiver<PublishRequest>) {
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                req = rx.recv() => {
                    let Some(req) = req else {
                        break;
                    };
                    self.on_request(req).await;
                }

                event = self.producer.consume() => {
                    match event {
                        Some(NSQEvent::Healthy()) => self.on_healthy().await,
                        Some(NSQEvent::Ok()) => self.on_ack().await,
                        Some(NSQEvent::Unhealthy()) => self.set_unhealthy(),
                        Some(NSQEvent::Message(_)) => {}
                        None => {
                            // The connection has stopped reconnecting.
                            // Start over with a new producer.
                            log::warn!("nsq: connection to {} closed, reconnecting", self.addr);
                            self.set_unhealthy();
                            tokio::time::sleep(RECREATE_DELAY).await;
                            self.producer = NSQProducerConfig::new(self.addr.clone()).build();
                        }
                    }
                }

                _ = ticker.tick(), if !self.waiting.is_empty() || !self.unacked.is_empty() => {
                    self.on_tick();
                }
            }
        }
    }

    fn set_healthy(&mut self) {
        self.healthy = true;
        self.healthy_flag.store(true, Ordering::Relaxed);
    }

    /// Marks the connection as down and fails the requests that must not
    /// wait for it.
    fn set_unhealthy(&mut self) {
        self.healthy = false;
        self.healthy_flag.store(false, Ordering::Relaxed);

        self.waiting.retain_mut(|msg| {
            if msg.wait {
                true
            } else {
                msg.respond(Err(NotConnected.into()));
                false
            }
        });
        // Unacknowledged messages stay in the queue so later
        // acknowledgements still match the right message. Answered ones are
        // not sent again.
        for sent in self.unacked.iter_mut().filter(|sent| !sent.msg.wait) {
            sent.msg.respond(Err(NotConnected.into()));
        }
    }

    async fn on_request(&mut self, req: PublishRequest) {
        if !req.wait && !self.healthy {
            _ = req.resp.send(Err(NotConnected.into()));
            return;
        }

        self.waiting.push_back(Message {
            msg: req.msg,
            wait: req.wait,
            resp: Some(req.resp),
            deadline: Instant::now() + self.limits.publish_timeout,
        });
        self.send_waiting().await;
    }

    /// Called when nsqd acknowledges the oldest message sent on the current
    /// connection.
    async fn on_ack(&mut self) {
        if let Some(mut acked) = self.unacked.pop_front() {
            let id = acked.msg.msg.id.clone();
            acked.msg.respond(Ok(id));
        }
        self.send_waiting().await;
    }

    /// Called when a connection to nsqd has been established.
    async fn on_healthy(&mut self) {
        self.set_healthy();

        // Acknowledgements arrive in order on the connection that carried the
        // message, and before the next connection reports healthy. Anything
        // still unacknowledged was lost with the previous connection.
        let now = Instant::now();
        let mut lost = std::mem::take(&mut self.unacked).into_iter();
        while let Some(mut sent) = lost.next() {
            if sent.msg.resp.is_none() {
                // The caller was already answered.
                continue;
            }
            if sent.msg.deadline <= now {
                self.fail_timed_out(&mut sent.msg);
                continue;
            }
            if sent.resends >= MAX_RESENDS {
                log::error!(
                    "nsq: giving up on message {}: not acknowledged by {} after {} attempts",
                    sent.msg.msg.id,
                    self.addr,
                    sent.resends + 1
                );
                sent.msg.respond(Err(anyhow!(
                    "unable to publish message: not acknowledged by nsqd at {} after {} attempts",
                    self.addr,
                    sent.resends + 1
                )));
                continue;
            }

            match self
                .producer
                .publish(&self.topic, sent.msg.msg.bytes.clone())
                .await
            {
                Ok(()) => {
                    sent.resends += 1;
                    sent.sent_at = Instant::now();
                    self.unacked.push_back(sent);
                }
                Err(_) => {
                    // The connection dropped again. Keep the rest for the next one.
                    self.unacked.push_back(sent);
                    self.unacked.extend(lost);
                    self.set_unhealthy();
                    return;
                }
            }
        }

        self.send_waiting().await;
    }

    /// Hands waiting messages to nsqd, oldest first, while the connection is
    /// healthy and there is room for more unacknowledged messages. Messages
    /// past their deadline fail instead of being sent.
    async fn send_waiting(&mut self) {
        while self.healthy && self.unacked.len() < self.limits.max_unacked {
            let Some(mut msg) = self.waiting.pop_front() else {
                return;
            };
            if msg.deadline <= Instant::now() {
                self.fail_timed_out(&mut msg);
                continue;
            }

            match self
                .producer
                .publish(&self.topic, msg.msg.bytes.clone())
                .await
            {
                Ok(()) => self.unacked.push_back(Unacked {
                    msg,
                    sent_at: Instant::now(),
                    resends: 0,
                }),
                Err(err) => {
                    log::debug!("nsq: publish failed, waiting for connection: {:?}", err);
                    self.waiting.push_front(msg);
                    self.set_unhealthy();
                    return;
                }
            }
        }
    }

    fn on_tick(&mut self) {
        let now = Instant::now();

        let mut waiting = std::mem::take(&mut self.waiting);
        waiting.retain_mut(|msg| {
            if msg.deadline <= now {
                self.fail_timed_out(msg);
                false
            } else {
                true
            }
        });
        self.waiting = waiting;

        let mut unacked = std::mem::take(&mut self.unacked);
        for sent in unacked.iter_mut() {
            if sent.msg.resp.is_some() && sent.msg.deadline <= now {
                self.fail_timed_out(&mut sent.msg);
            }
        }
        self.unacked = unacked;

        let stuck = self
            .unacked
            .front()
            .is_some_and(|sent| sent.sent_at + self.limits.ack_timeout <= now);
        if self.healthy && stuck {
            // Messages are resent once the new connection is healthy.
            log::warn!(
                "nsq: no acknowledgement from {} in {:?}, reconnecting",
                self.addr,
                self.limits.ack_timeout
            );
            self.set_unhealthy();
            self.producer = NSQProducerConfig::new(self.addr.clone()).build();
        }
    }

    fn fail_timed_out(&self, msg: &mut Message) {
        msg.respond(Err(anyhow!(
            "unable to publish message: not acknowledged by nsqd at {} within {:?}",
            self.addr,
            self.limits.publish_timeout
        )));
    }
}

impl Topic for NsqTopic {
    fn publish(
        &self,
        msg: MessageData,
        _ordering_key: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<MessageId>> + Send + '_>> {
        let txs: Vec<_> = self.order().into_iter().map(|p| p.tx.clone()).collect();
        Box::pin(async move {
            let Some(first) = txs.first() else {
                return Err(anyhow!("no nsqd host configured to publish to"));
            };

            // Encode once: every nsqd tried gets the same message ID, so a
            // message delivered by more than one of them can be recognized.
            let msg = Encoded::new(msg)?;

            // With more than one nsqd, try each without waiting so a
            // disconnected one fails over to the next.
            if txs.len() > 1 {
                for tx in &txs {
                    match send(tx, msg.clone(), false).await {
                        Err(err) if err.is::<NotConnected>() => continue,
                        result => return result,
                    }
                }
            }

            // No connection is healthy: wait for one to come back.
            send(first, msg, true).await
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct EncodedMessage {
    pub id: MessageId,
    pub attrs: HashMap<String, String>,
    pub body: Option<serde_json::Value>,
}

impl EncodedMessage {
    pub fn new_for_data(msg: MessageData) -> Self {
        let body = serde_json::from_slice(&msg.raw_body).unwrap_or_default();
        Self {
            id: xid::new().to_string(),
            attrs: msg.attrs,
            body,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    fn encoded() -> Encoded {
        Encoded::new(MessageData {
            attrs: HashMap::new(),
            raw_body: b"{\"hello\":\"world\"}".to_vec(),
        })
        .unwrap()
    }

    fn limits(publish_timeout_ms: u64, ack_timeout_ms: u64, max_unacked: usize) -> Limits {
        Limits {
            publish_timeout: Duration::from_millis(publish_timeout_ms),
            ack_timeout: Duration::from_millis(ack_timeout_ms),
            max_unacked,
        }
    }

    fn start(addr: String, limits: Limits) -> mpsc::Sender<PublishRequest> {
        let topic = NSQTopic::new("test").unwrap();
        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(Publisher::new(addr, topic, limits).run(rx));
        tx
    }

    async fn publish(tx: &mpsc::Sender<PublishRequest>) -> oneshot::Receiver<Result<MessageId>> {
        let (resp, rx) = oneshot::channel();
        let req = PublishRequest {
            msg: encoded(),
            wait: true,
            resp,
        };
        tx.send(req).await.unwrap();
        rx
    }

    async fn result(resp: oneshot::Receiver<Result<MessageId>>) -> Result<MessageId> {
        tokio::time::timeout(Duration::from_secs(5), resp)
            .await
            .expect("publish should not hang")
            .expect("publisher should respond")
    }

    fn unused_addr() -> String {
        // Bind and drop a listener to get a local port nobody listens on.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().to_string()
    }

    /// What a fake nsqd connection does with the PUB commands it receives.
    #[derive(Clone, Copy)]
    enum Mode {
        Ack,
        Ignore,
    }

    /// A minimal nsqd that handles the producer side of the protocol. Each
    /// accepted connection uses the next mode in `modes` (the last one
    /// repeats), and the IDs of the messages received are sent to the
    /// returned channel.
    async fn fake_nsqd(modes: Vec<Mode>) -> (String, mpsc::UnboundedReceiver<MessageId>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (pubs_tx, pubs_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            for i in 0.. {
                let (stream, _) = listener.accept().await.unwrap();
                let mode = modes[i.min(modes.len() - 1)];
                tokio::spawn(serve(stream, mode, pubs_tx.clone()));
            }
        });
        (addr, pubs_rx)
    }

    async fn write_response(stream: &mut BufReader<TcpStream>, body: &[u8]) {
        let mut frame = Vec::new();
        frame.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
        frame.extend_from_slice(&0u32.to_be_bytes()); // FrameTypeResponse
        frame.extend_from_slice(body);
        stream.get_mut().write_all(&frame).await.unwrap();
    }

    async fn serve(stream: TcpStream, mode: Mode, pubs: mpsc::UnboundedSender<MessageId>) {
        let mut stream = BufReader::new(stream);
        let mut magic = [0u8; 4];
        if stream.read_exact(&mut magic).await.is_err() {
            return;
        }

        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let Ok(size) = stream.read_u32().await else {
                return;
            };
            let mut body = vec![0u8; size as usize];
            if stream.read_exact(&mut body).await.is_err() {
                return;
            }

            if line.starts_with("IDENTIFY") {
                let settings = serde_json::json!({
                    "max_rdy_count": 2500, "version": "1.3.0", "max_msg_timeout": 900000,
                    "msg_timeout": 60000, "tls_v1": false, "deflate": false,
                    "deflate_level": 6, "max_deflate_level": 6, "snappy": false,
                    "sample_rate": 0, "auth_required": false,
                    "output_buffer_size": 16384, "output_buffer_timeout": 250,
                });
                write_response(&mut stream, settings.to_string().as_bytes()).await;
            } else if line.starts_with("PUB") {
                let msg: EncodedMessage = serde_json::from_slice(&body).unwrap();
                _ = pubs.send(msg.id);
                if let Mode::Ack = mode {
                    write_response(&mut stream, b"OK").await;
                }
            }
        }
    }

    #[tokio::test]
    async fn publish_fails_when_nsqd_is_unreachable() {
        let tx = start(unused_addr(), limits(300, 10_000, 16));

        // Every request gets an error instead of hanging, and the publisher
        // keeps serving requests afterwards.
        for _ in 0..2 {
            assert!(result(publish(&tx).await).await.is_err());
        }
    }

    #[tokio::test]
    async fn publish_succeeds_once_acknowledged() {
        let (addr, mut pubs) = fake_nsqd(vec![Mode::Ack]).await;
        let tx = start(addr, limits(2_000, 10_000, 16));

        for _ in 0..3 {
            let id = result(publish(&tx).await).await.unwrap();
            assert_eq!(pubs.recv().await.unwrap(), id);
        }
    }

    #[tokio::test]
    async fn unacknowledged_messages_are_bounded() {
        let (addr, mut pubs) = fake_nsqd(vec![Mode::Ignore]).await;
        let tx = start(addr, limits(500, 60_000, 2));

        let mut resps = Vec::new();
        for _ in 0..5 {
            resps.push(publish(&tx).await);
        }

        // Nothing is acknowledged, so every publish fails at its deadline
        // instead of succeeding or hanging.
        for resp in resps {
            assert!(result(resp).await.is_err());
        }

        // Only `max_unacked` messages were handed to nsqd.
        let mut received = 0;
        while pubs.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(received, 2);
    }

    #[tokio::test]
    async fn stuck_connection_is_replaced_and_message_resent() {
        // The first connection never acknowledges, the next ones do.
        let (addr, mut pubs) = fake_nsqd(vec![Mode::Ignore, Mode::Ack]).await;
        let tx = start(addr, limits(4_000, 300, 16));

        let id = result(publish(&tx).await).await.unwrap();

        // The same message, with the same ID, was sent on both connections.
        assert_eq!(pubs.recv().await.unwrap(), id);
        assert_eq!(pubs.recv().await.unwrap(), id);
    }

    #[tokio::test]
    async fn expired_waiting_message_is_not_sent() {
        let topic = NSQTopic::new("test").unwrap();
        let mut publisher = Publisher::new("127.0.0.1:1".to_string(), topic, LIMITS);
        publisher.set_healthy();

        let (resp, rx) = oneshot::channel();
        publisher.waiting.push_back(Message {
            msg: encoded(),
            wait: true,
            resp: Some(resp),
            deadline: Instant::now() - Duration::from_millis(1),
        });
        publisher.send_waiting().await;

        let err = rx.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("not acknowledged"), "{err}");
        assert!(publisher.unacked.is_empty());
    }

    #[tokio::test]
    async fn unacknowledged_no_wait_message_fails_over_when_connection_drops() {
        let topic = NSQTopic::new("test").unwrap();
        let mut publisher = Publisher::new("127.0.0.1:1".to_string(), topic, LIMITS);
        publisher.set_healthy();

        let (resp, rx) = oneshot::channel();
        publisher.unacked.push_back(Unacked {
            msg: Message {
                msg: encoded(),
                wait: false,
                resp: Some(resp),
                deadline: Instant::now() + Duration::from_secs(60),
            },
            sent_at: Instant::now(),
            resends: 0,
        });
        publisher.set_unhealthy();

        // The caller can try another nsqd right away...
        assert!(rx.await.unwrap().unwrap_err().is::<NotConnected>());
        // ...and the entry stays to match acknowledgements, without being
        // answered or sent again.
        assert_eq!(publisher.unacked.len(), 1);
        assert!(publisher.unacked[0].msg.resp.is_none());
    }

    #[tokio::test]
    async fn publish_skips_a_disconnected_nsqd() {
        // The first nsqd is down, the second one acknowledges.
        let (up, mut pubs) = fake_nsqd(vec![Mode::Ack]).await;
        let down = unused_addr();
        let cfg = pb::PubSubTopic {
            cloud_name: "test".to_string(),
            ..Default::default()
        };
        let topic = NsqTopic::new(&[down, up], &cfg);

        // Wait for the healthy publisher to connect.
        tokio::time::timeout(Duration::from_secs(5), async {
            while !topic.publishers[1].healthy.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("publisher should connect");

        for _ in 0..4 {
            let msg = MessageData {
                attrs: HashMap::new(),
                raw_body: b"{}".to_vec(),
            };
            let id = tokio::time::timeout(Duration::from_secs(5), topic.publish(msg, None))
                .await
                .expect("publish should not hang")
                .unwrap();
            assert_eq!(pubs.recv().await.unwrap(), id);
        }
    }

    fn topic_with(healthy: &[bool]) -> NsqTopic {
        let publishers = healthy
            .iter()
            .map(|&h| PublisherHandle {
                tx: mpsc::channel(1).0,
                healthy: Arc::new(AtomicBool::new(h)),
            })
            .collect();
        NsqTopic {
            publishers,
            next: AtomicUsize::new(0),
        }
    }

    fn order(topic: &NsqTopic) -> Vec<usize> {
        topic
            .order()
            .into_iter()
            .map(|p| {
                topic
                    .publishers
                    .iter()
                    .position(|q| std::ptr::eq(p, q))
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn order_puts_healthy_publishers_first_and_rotates() {
        let topic = topic_with(&[true, false, true]);
        assert_eq!(order(&topic), vec![0, 2, 1]);
        assert_eq!(order(&topic), vec![2, 0, 1]);
        assert_eq!(order(&topic), vec![2, 0, 1]);
        assert_eq!(order(&topic), vec![0, 2, 1]);
    }

    #[test]
    fn order_when_none_is_healthy() {
        let topic = topic_with(&[false, false]);
        assert_eq!(order(&topic), vec![0, 1]);
        assert_eq!(order(&topic), vec![1, 0]);
    }

    #[test]
    fn order_without_publishers() {
        assert!(topic_with(&[]).order().is_empty());
    }

    #[tokio::test]
    async fn publish_without_waiting_fails_fast_when_disconnected() {
        let tx = start(unused_addr(), limits(60_000, 60_000, 16));

        let result = tokio::time::timeout(Duration::from_secs(5), send(&tx, encoded(), false))
            .await
            .expect("publish without waiting should not wait for the connection");
        assert!(result.unwrap_err().is::<NotConnected>());
    }
}
