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

/// How long a publish waits for the connection to nsqd to become healthy
/// before failing.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long to wait before creating a new producer when the previous one
/// has stopped reconnecting on its own.
const RECREATE_DELAY: Duration = Duration::from_secs(1);

/// How many times a message that was never acknowledged is sent again
/// after a reconnect before it is dropped.
const MAX_RESENDS: u32 = 3;

struct PublishRequest {
    msg: MessageData,
    resp: oneshot::Sender<Result<MessageId>>,
}

/// A message waiting for a healthy connection to nsqd.
struct Waiting {
    id: MessageId,
    bytes: Vec<u8>,
    resp: oneshot::Sender<Result<MessageId>>,
    deadline: Instant,
}

/// A message handed to nsqd that has not been acknowledged yet.
struct Unacked {
    id: MessageId,
    bytes: Vec<u8>,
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
        tokio::spawn(Publisher::new(addr, topic, CONNECT_TIMEOUT).run(rx));
        NsqTopic { tx }
    }
}

/// Publishes messages on a single nsqd connection.
///
/// The connection reconnects on its own after I/O errors, but stops for good
/// after other errors (such as a fatal protocol error), in which case a new
/// producer is created. While the connection is down, publish requests wait
/// up to `connect_timeout` for it to come back and then fail.
///
/// nsqd acknowledges each published message, in order, on the connection that
/// carried it. Messages are kept until they are acknowledged, and the ones
/// still unacknowledged when the connection comes back (written to a
/// connection that dropped, or never written at all) are sent again.
struct Publisher {
    addr: String,
    topic: Arc<NSQTopic>,
    connect_timeout: Duration,
    producer: NSQProducer,
    healthy: bool,
    waiting: VecDeque<Waiting>,
    unacked: VecDeque<Unacked>,
}

impl Publisher {
    fn new(addr: String, topic: Arc<NSQTopic>, connect_timeout: Duration) -> Self {
        let producer = NSQProducerConfig::new(addr.clone()).build();
        Self {
            addr,
            topic,
            connect_timeout,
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
                        Some(NSQEvent::Ok()) => {
                            self.unacked.pop_front();
                        }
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

                _ = ticker.tick(), if !self.waiting.is_empty() => self.expire_waiting(),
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

        let msg = Waiting {
            id: encoded.id,
            bytes,
            resp: req.resp,
            deadline: Instant::now() + self.connect_timeout,
        };

        if self.healthy && self.waiting.is_empty() {
            if let Err(msg) = self.publish(msg).await {
                self.healthy = false;
                self.waiting.push_back(msg);
            }
        } else {
            self.waiting.push_back(msg);
        }
    }

    /// Called when a connection to nsqd has been established.
    async fn on_healthy(&mut self) {
        self.healthy = true;

        // Acknowledgements arrive in order on the connection that carried the
        // message, and before the next connection reports healthy. Anything
        // still unacknowledged was lost with the previous connection.
        let lost = std::mem::take(&mut self.unacked);
        let mut lost = lost.into_iter();
        while let Some(mut msg) = lost.next() {
            if msg.resends >= MAX_RESENDS {
                log::error!(
                    "nsq: dropping message {}: not acknowledged by {} after {} attempts",
                    msg.id,
                    self.addr,
                    msg.resends + 1
                );
                continue;
            }

            match self.producer.publish(&self.topic, msg.bytes.clone()).await {
                Ok(()) => {
                    msg.resends += 1;
                    self.unacked.push_back(msg);
                }
                Err(_) => {
                    // The connection dropped again. Keep the rest for the next one.
                    self.healthy = false;
                    self.unacked.push_back(msg);
                    self.unacked.extend(lost);
                    return;
                }
            }
        }

        while let Some(msg) = self.waiting.pop_front() {
            if let Err(msg) = self.publish(msg).await {
                self.healthy = false;
                self.waiting.push_front(msg);
                return;
            }
        }
    }

    /// Hands the message to the producer. On failure the message is given
    /// back so it can be sent once the connection is healthy again.
    async fn publish(&mut self, msg: Waiting) -> std::result::Result<(), Waiting> {
        match self.producer.publish(&self.topic, msg.bytes.clone()).await {
            Ok(()) => {
                _ = msg.resp.send(Ok(msg.id.clone()));
                self.unacked.push_back(Unacked {
                    id: msg.id,
                    bytes: msg.bytes,
                    resends: 0,
                });
                Ok(())
            }
            Err(err) => {
                log::debug!("nsq: publish failed, waiting for connection: {:?}", err);
                Err(msg)
            }
        }
    }

    fn expire_waiting(&mut self) {
        let now = Instant::now();
        while self.waiting.front().is_some_and(|msg| msg.deadline <= now) {
            let msg = self.waiting.pop_front().expect("front exists");
            _ = msg.resp.send(Err(anyhow!(
                "unable to publish message: no healthy connection to nsqd at {}",
                self.addr
            )));
        }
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

    fn request() -> (PublishRequest, oneshot::Receiver<Result<MessageId>>) {
        let (resp, rx) = oneshot::channel();
        let msg = MessageData {
            attrs: HashMap::new(),
            raw_body: b"{\"hello\":\"world\"}".to_vec(),
        };
        (PublishRequest { msg, resp }, rx)
    }

    #[tokio::test]
    async fn publish_fails_when_nsqd_is_unreachable() {
        // Bind and drop a listener to get a local port nobody listens on.
        let addr = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().to_string()
        };

        let topic = NSQTopic::new("test").unwrap();
        let (tx, rx) = mpsc::channel(32);
        tokio::spawn(Publisher::new(addr, topic, Duration::from_millis(300)).run(rx));

        // Every request gets an error instead of hanging, and the publisher
        // keeps serving requests afterwards.
        for _ in 0..2 {
            let (req, resp) = request();
            tx.send(req).await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), resp)
                .await
                .expect("publish should not hang")
                .expect("publisher should respond");
            assert!(result.is_err());
        }
    }
}
