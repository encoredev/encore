use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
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

struct PublishRequest {
    msg: MessageData,
    resp: oneshot::Sender<Result<MessageId>>,
}

/// A message being published.
struct Message {
    id: MessageId,
    bytes: Vec<u8>,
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

#[derive(Debug)]
pub struct NsqTopic {
    tx: mpsc::Sender<PublishRequest>,
}

impl NsqTopic {
    pub(super) fn new(addr: String, cfg: &pb::PubSubTopic) -> Self {
        let topic =
            NSQTopic::new(&cfg.cloud_name).expect("cloud_name should be valid NSQ topic name");
        let (tx, rx) = mpsc::channel::<PublishRequest>(32);
        tokio::spawn(Publisher::new(addr, topic, LIMITS).run(rx));
        NsqTopic { tx }
    }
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
struct Publisher {
    addr: String,
    topic: Arc<NSQTopic>,
    limits: Limits,
    producer: NSQProducer,
    healthy: bool,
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
                        Some(NSQEvent::Unhealthy()) => self.healthy = false,
                        Some(NSQEvent::Message(_)) => {}
                        None => {
                            // The connection has stopped reconnecting.
                            // Start over with a new producer.
                            log::warn!("nsq: connection to {} closed, reconnecting", self.addr);
                            self.healthy = false;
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

    async fn on_request(&mut self, req: PublishRequest) {
        let encoded = EncodedMessage::new_for_data(req.msg);
        let bytes = match serde_json::to_vec(&encoded) {
            Ok(bytes) => bytes,
            Err(err) => {
                _ = req
                    .resp
                    .send(Err(anyhow!(err).context("unable to serialize message")));
                return;
            }
        };

        self.waiting.push_back(Message {
            id: encoded.id,
            bytes,
            resp: Some(req.resp),
            deadline: Instant::now() + self.limits.publish_timeout,
        });
        self.send_waiting().await;
    }

    /// Called when nsqd acknowledges the oldest message sent on the current
    /// connection.
    async fn on_ack(&mut self) {
        if let Some(mut acked) = self.unacked.pop_front() {
            let id = acked.msg.id.clone();
            acked.msg.respond(Ok(id));
        }
        self.send_waiting().await;
    }

    /// Called when a connection to nsqd has been established.
    async fn on_healthy(&mut self) {
        self.healthy = true;

        // Acknowledgements arrive in order on the connection that carried the
        // message, and before the next connection reports healthy. Anything
        // still unacknowledged was lost with the previous connection.
        let now = Instant::now();
        let mut lost = std::mem::take(&mut self.unacked).into_iter();
        while let Some(mut sent) = lost.next() {
            if sent.msg.resp.is_none() {
                // The caller was already told the publish failed.
                continue;
            }
            if sent.msg.deadline <= now {
                self.fail_timed_out(&mut sent.msg);
                continue;
            }
            if sent.resends >= MAX_RESENDS {
                log::error!(
                    "nsq: giving up on message {}: not acknowledged by {} after {} attempts",
                    sent.msg.id,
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
                .publish(&self.topic, sent.msg.bytes.clone())
                .await
            {
                Ok(()) => {
                    sent.resends += 1;
                    sent.sent_at = Instant::now();
                    self.unacked.push_back(sent);
                }
                Err(_) => {
                    // The connection dropped again. Keep the rest for the next one.
                    self.healthy = false;
                    self.unacked.push_back(sent);
                    self.unacked.extend(lost);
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

            match self.producer.publish(&self.topic, msg.bytes.clone()).await {
                Ok(()) => self.unacked.push_back(Unacked {
                    msg,
                    sent_at: Instant::now(),
                    resends: 0,
                }),
                Err(err) => {
                    log::debug!("nsq: publish failed, waiting for connection: {:?}", err);
                    self.healthy = false;
                    self.waiting.push_front(msg);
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

        // Unacknowledged messages stay in the queue so later
        // acknowledgements still match the right message.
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
            self.healthy = false;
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
        let tx = self.tx.clone();
        Box::pin(async move {
            let (resp_tx, resp_rx) = oneshot::channel::<Result<MessageId>>();
            let req = PublishRequest { msg, resp: resp_tx };
            tx.send(req).await.context("failed to send message")?;

            resp_rx.await.context("failed to receive response")?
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

    fn request() -> (PublishRequest, oneshot::Receiver<Result<MessageId>>) {
        let (resp, rx) = oneshot::channel();
        let msg = MessageData {
            attrs: HashMap::new(),
            raw_body: b"{\"hello\":\"world\"}".to_vec(),
        };
        (PublishRequest { msg, resp }, rx)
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
        let (req, resp) = request();
        tx.send(req).await.unwrap();
        resp
    }

    async fn result(resp: oneshot::Receiver<Result<MessageId>>) -> Result<MessageId> {
        tokio::time::timeout(Duration::from_secs(5), resp)
            .await
            .expect("publish should not hang")
            .expect("publisher should respond")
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
        // Bind and drop a listener to get a local port nobody listens on.
        let addr = {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().to_string()
        };
        let tx = start(addr, limits(300, 10_000, 16));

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
        publisher.healthy = true;

        let (resp, rx) = oneshot::channel();
        publisher.waiting.push_back(Message {
            id: "expired".to_string(),
            bytes: b"{}".to_vec(),
            resp: Some(resp),
            deadline: Instant::now() - Duration::from_millis(1),
        });
        publisher.send_waiting().await;

        let err = rx.await.unwrap().unwrap_err();
        assert!(err.to_string().contains("not acknowledged"), "{err}");
        assert!(publisher.unacked.is_empty());
    }
}
