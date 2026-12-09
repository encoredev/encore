use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use bytes::Bytes;
use encore_nsq::{Publisher, Source};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::encore::runtime::v1 as pb;
use crate::pubsub::batch::{self, Batch};
use crate::pubsub::{self, MessageData, MessageId, Topic};

/// The largest message the local broker takes, as published: the encoded
/// envelope of body and attributes. A larger one is refused here, before it
/// is sent, rather than truncated.
pub(super) const MAX_MESSAGE_SIZE: usize = 10 * 1024 * 1024;

/// The most bytes of encoded messages, with their framing, one MPUB carries,
/// well within the 64 MiB body the local broker takes.
const MAX_MPUB_BYTES: usize = 16 * 1024 * 1024;

/// A batch with each message encoded, or why it could not be, and its key.
type Encoded = Vec<(Result<(MessageId, Vec<u8>)>, Option<String>)>;

/// The runs `batch` is sent in, one MPUB each, cut by the messages' sizes as
/// encoded: an MPUB frames each with its 4-byte size.
fn mpub_runs(batch: &Encoded) -> Vec<std::ops::Range<usize>> {
    batch::chunks(
        batch
            .iter()
            .map(|(encoded, _)| encoded.as_ref().map_or(0, |(_, bytes)| 4 + bytes.len())),
        pubsub::MAX_BATCH_SIZE,
        MAX_MPUB_BYTES,
    )
}

/// A topic on one or more brokers: each publish goes to the next broker in
/// turn that is connected, and waits for one to be for
/// [`encore_nsq::CONNECT_WAIT`]. A message no broker acknowledged is sent
/// again, to whichever is connected, a few times; it may then be published
/// twice, with the same id.
#[derive(Debug)]
pub struct NsqTopic {
    publisher: Publisher,
    /// The topic's name on the brokers.
    name: String,
}

impl NsqTopic {
    pub(super) fn new(sources: &[Source], cfg: &pb::PubSubTopic) -> Self {
        assert!(
            encore_nsq::protocol::valid_name(&cfg.cloud_name),
            "cloud_name should be valid NSQ topic name"
        );
        NsqTopic {
            publisher: Publisher::new(sources.to_vec()),
            name: cfg.cloud_name.clone(),
        }
    }

    /// Sends encoded messages to a broker, answering once it has taken them
    /// all, or why none did.
    async fn send(&self, ids: Vec<MessageId>, bodies: Vec<Vec<u8>>) -> Result<Vec<MessageId>> {
        let bodies = bodies.into_iter().map(Bytes::from).collect();
        self.publisher
            .publish(&self.name, bodies)
            .await
            .map_err(|err| anyhow!("failed to publish message: {err}"))?;
        Ok(ids)
    }

    /// Publishes one run of a batch with one MPUB. A message that could not
    /// be encoded fails alone, along with the later ones of its key.
    async fn publish_run(&self, run: Encoded) -> Vec<Result<MessageId>> {
        let mut answers: Vec<Option<Result<MessageId>>> = Vec::with_capacity(run.len());
        let (mut ids, mut bodies) = (Vec::new(), Vec::new());
        let mut failed_keys: Vec<String> = Vec::new();
        for (encoded, key) in run {
            if let Some(key) = key.as_ref().filter(|k| failed_keys.contains(k)) {
                answers.push(Some(Err(batch::skipped(key))));
                continue;
            }
            match encoded {
                Ok((id, bytes)) => {
                    answers.push(None);
                    ids.push(id);
                    bodies.push(bytes);
                }
                Err(err) => {
                    failed_keys.extend(key);
                    answers.push(Some(Err(err)));
                }
            }
        }
        if !bodies.is_empty() {
            let sent = match self.send(ids, bodies).await {
                Ok(ids) => ids.into_iter().map(Ok).collect::<Vec<_>>(),
                Err(err) => {
                    let err = format!("{err:#}");
                    let unanswered = answers.iter().filter(|a| a.is_none()).count();
                    (0..unanswered).map(|_| Err(anyhow!("{err}"))).collect()
                }
            };
            let mut sent = sent.into_iter();
            for slot in answers.iter_mut().filter(|a| a.is_none()) {
                *slot = sent.next();
            }
        }
        answers
            .into_iter()
            .map(|a| a.unwrap_or_else(|| Err(anyhow!("the broker did not answer for the message"))))
            .collect()
    }
}

impl Topic for NsqTopic {
    fn publish(
        &self,
        msg: MessageData,
        ordering_key: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<MessageId>> + Send + '_>> {
        Box::pin(async move {
            let (id, bytes) = encode(msg, ordering_key)?;
            let mut ids = self.send(vec![id], vec![bytes]).await?;
            ids.pop()
                .context("the broker did not answer for the message")
        })
    }

    /// One MPUB for each run of the batch that fits in one, encoded.
    fn publish_batch(
        &self,
        batch: Batch,
    ) -> Pin<Box<dyn Future<Output = Vec<Result<MessageId>>> + Send + '_>> {
        Box::pin(async move {
            let encoded: Encoded = batch
                .into_iter()
                .map(|(msg, key)| (encode(msg, key.clone()), key))
                .collect();
            let ranges = mpub_runs(&encoded);
            batch::publish_in_chunks(encoded, ranges, |run| self.publish_run(run)).await
        })
    }
}

/// Encodes a message as the envelope its subscribers decode, with a new id;
/// an error if it is larger than the broker takes.
fn encode(msg: MessageData, ordering_key: Option<String>) -> Result<(MessageId, Vec<u8>)> {
    let encoded = EncodedMessage::new_for_data(msg, ordering_key);
    let bytes = serde_json::to_vec(&encoded).context("failed to encode message")?;
    if bytes.len() > MAX_MESSAGE_SIZE {
        return Err(anyhow!(
            "the message is {} bytes encoded, more than the {MAX_MESSAGE_SIZE} bytes \
             (10 MiB) Pub/Sub takes locally",
            bytes.len()
        ));
    }
    Ok((encoded.id, bytes))
}

/// A message as it is published to NSQ: the body the broker stores and hands
/// to subscribers.
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct EncodedMessage {
    pub id: MessageId,
    pub attrs: HashMap<String, String>,
    /// The body, when it is JSON: as it was published, byte for byte.
    pub body: Option<Box<RawValue>>,
    /// The body, base64-encoded, when it is not JSON as it stands (a
    /// `[]byte` or protobuf topic's, say); `body` is then null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_base64: Option<String>,
    /// The key the local broker delivers the message in order by, on an
    /// ordered topic. NSQ has no ordering keys, and the client sends only
    /// nsqd's commands, so the broker reads the key from here; an nsqd
    /// carries it along unread. Subscribers read it from here too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordering_key: Option<String>,
}

impl EncodedMessage {
    pub fn new_for_data(msg: MessageData, ordering_key: Option<String>) -> Self {
        // JSON is carried as it is, readable by the broker and the
        // dashboard; anything else, or JSON a round trip through `RawValue`
        // would change (surrounded by whitespace), as base64.
        let json = std::str::from_utf8(&msg.raw_body)
            .ok()
            .and_then(|text| RawValue::from_string(text.to_string()).ok())
            .filter(|raw| raw.get().as_bytes() == msg.raw_body.as_slice());
        let body_base64 = match json {
            Some(_) => None,
            None => Some(base64::engine::general_purpose::STANDARD.encode(&msg.raw_body)),
        };
        Self {
            id: xid::new().to_string(),
            attrs: msg.attrs,
            body: json,
            body_base64,
            ordering_key,
        }
    }

    /// The body as it was published. A message from an older publisher, or
    /// the dashboard, whose body is a JSON value, has it as JSON.
    pub fn raw_body(&self) -> Result<Vec<u8>> {
        match (&self.body_base64, &self.body) {
            (Some(encoded), _) => base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .context("invalid base64 message body"),
            (None, Some(json)) => Ok(json.get().as_bytes().to_vec()),
            (None, None) => Ok(b"null".to_vec()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use encore_nsq::CONNECT_WAIT;
    use tokio::sync::mpsc;

    use super::*;

    fn message(body_len: usize) -> MessageData {
        MessageData {
            attrs: HashMap::new(),
            raw_body: serde_json::to_vec(&"x".repeat(body_len)).unwrap(),
        }
    }

    /// What the fake nsqd answers a PUB with: closing the connection.
    const CLOSE: (i32, &[u8]) = (-1, b"");

    /// An nsqd that answers the handshake, and then each PUB with what
    /// `answers` hands it, in order: a response (`OK`), an error frame, or
    /// [`CLOSE`]. It serves one connection at a time, for as long as the
    /// client keeps it.
    async fn fake_nsqd(
        answers: mpsc::UnboundedReceiver<(i32, &'static [u8])>,
    ) -> std::net::SocketAddr {
        fake_nsqd_refusing(answers, 0).await
    }

    /// Like [`fake_nsqd`], refusing the first `refused` handshakes.
    async fn fake_nsqd_refusing(
        answers: mpsc::UnboundedReceiver<(i32, &'static [u8])>,
        refused: usize,
    ) -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        fake_nsqd_on(listener, answers, refused)
    }

    fn fake_nsqd_on(
        listener: tokio::net::TcpListener,
        mut answers: mpsc::UnboundedReceiver<(i32, &'static [u8])>,
        mut refused: usize,
    ) -> std::net::SocketAddr {
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                serve(stream, &mut answers, &mut refused).await;
            }
        });
        addr
    }

    /// Serves one connection as [`fake_nsqd`] does.
    async fn serve(
        stream: tokio::net::TcpStream,
        answers: &mut mpsc::UnboundedReceiver<(i32, &'static [u8])>,
        refused: &mut usize,
    ) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let (rd, mut wr) = stream.into_split();
        let mut rd = BufReader::new(rd);
        let mut magic = [0u8; 4];
        if rd.read_exact(&mut magic).await.is_err() {
            return;
        }
        let frame = |kind: i32, data: &[u8]| {
            let mut out = ((4 + data.len()) as u32).to_be_bytes().to_vec();
            out.extend_from_slice(&kind.to_be_bytes());
            out.extend_from_slice(data);
            out
        };
        loop {
            let mut line = String::new();
            if rd.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let command = line
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_string();
            if command == "IDENTIFY" || command == "PUB" || command == "MPUB" {
                let Ok(size) = rd.read_u32().await else {
                    return;
                };
                let mut body = vec![0u8; size as usize];
                if rd.read_exact(&mut body).await.is_err() {
                    return;
                }
            }
            let reply = match command.as_str() {
                "IDENTIFY" if *refused > 0 => {
                    *refused -= 1;
                    frame(1, b"E_INVALID")
                }
                "IDENTIFY" => frame(0, br#"{"max_rdy_count":2500,"version":"1.2.1","max_msg_timeout":900000,"msg_timeout":60000,"tls_v1":false,"deflate":false,"deflate_level":0,"max_deflate_level":6,"snappy":false,"sample_rate":0,"auth_required":false,"output_buffer_size":16384,"output_buffer_timeout":250}"#),
                "PUB" | "MPUB" => match answers.recv().await {
                    Some(CLOSE) | None => return,
                    Some((kind, data)) => frame(kind, data),
                },
                _ => continue,
            };
            if wr.write_all(&reply).await.is_err() {
                return;
            }
        }
    }

    /// An address nothing listens on.
    async fn nobody() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    }

    fn topic(addr: std::net::SocketAddr) -> NsqTopic {
        topic_on(&[addr])
    }

    fn topic_on(addrs: &[std::net::SocketAddr]) -> NsqTopic {
        let sources: Vec<Source> = addrs.iter().map(|a| Source::Nsqd(a.to_string())).collect();
        NsqTopic::new(
            &sources,
            &pb::PubSubTopic {
                cloud_name: "orders".to_string(),
                ..Default::default()
            },
        )
    }

    #[tokio::test]
    async fn a_publish_is_answered_once_the_broker_acknowledges_it() {
        let (answer, answers) = mpsc::unbounded_channel();
        let topic = topic(fake_nsqd(answers).await);
        let publish = topic.publish(message(3), None);
        tokio::pin!(publish);
        // Sent, and not yet acknowledged: not answered.
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut publish)
                .await
                .is_err()
        );
        answer.send((0, b"OK")).unwrap();
        let id = tokio::time::timeout(Duration::from_secs(5), publish)
            .await
            .expect("answered once acknowledged")
            .unwrap();
        assert!(!id.is_empty());
    }

    #[tokio::test]
    async fn a_publish_the_broker_refuses_is_an_error_and_the_next_goes_through() {
        let (answer, answers) = mpsc::unbounded_channel();
        let topic = topic(fake_nsqd(answers).await);
        let five = Duration::from_secs(5);
        answer.send((1, b"E_BAD_MESSAGE")).unwrap();
        let refused = tokio::time::timeout(five, topic.publish(message(3), None))
            .await
            .expect("answered");
        assert!(refused.is_err(), "{refused:?}");

        // An nsqd closes the connection after such an error; this one
        // carries on, and so does the client.
        answer.send((0, b"OK")).unwrap();
        tokio::time::timeout(five, topic.publish(message(3), None))
            .await
            .expect("answered")
            .unwrap();
    }

    #[tokio::test]
    async fn a_batch_is_published_whole_and_answered_in_order() {
        let (answer, answers) = mpsc::unbounded_channel();
        let topic = topic(fake_nsqd(answers).await);
        let five = Duration::from_secs(5);
        // One MPUB, acknowledged once.
        answer.send((0, b"OK")).unwrap();
        let batch = (0..3).map(|_| (message(3), None)).collect();
        let ids = tokio::time::timeout(five, topic.publish_batch(batch))
            .await
            .expect("answered");
        let ids: Vec<_> = ids.into_iter().map(Result::unwrap).collect();
        assert_eq!(ids.len(), 3);
        assert!(ids[0] != ids[1] && ids[1] != ids[2]);

        // Refused whole.
        answer.send((1, b"E_BAD_MESSAGE")).unwrap();
        let batch = (0..2).map(|_| (message(3), None)).collect();
        let refused = tokio::time::timeout(five, topic.publish_batch(batch))
            .await
            .expect("answered");
        assert!(refused.iter().all(Result::is_err), "{refused:?}");
    }

    #[tokio::test]
    async fn a_message_too_large_fails_alone_and_takes_its_later_key_with_it() {
        let (answer, answers) = mpsc::unbounded_channel();
        let topic = topic(fake_nsqd(answers).await);
        answer.send((0, b"OK")).unwrap();
        let batch = vec![
            (message(MAX_MESSAGE_SIZE), Some("a".to_string())),
            (message(3), Some("b".to_string())),
            (message(3), Some("a".to_string())),
        ];
        let results = tokio::time::timeout(Duration::from_secs(5), topic.publish_batch(batch))
            .await
            .expect("answered");
        assert!(
            results[0]
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("10 MiB")
        );
        assert!(results[1].is_ok());
        assert!(
            results[2]
                .as_ref()
                .unwrap_err()
                .to_string()
                .contains("\"a\"")
        );
    }

    #[tokio::test]
    async fn a_broker_that_refuses_the_handshake_is_tried_again() {
        let (answer, answers) = mpsc::unbounded_channel();
        let topic = topic(fake_nsqd_refusing(answers, 2).await);
        answer.send((0, b"OK")).unwrap();
        tokio::time::timeout(Duration::from_secs(5), topic.publish(message(3), None))
            .await
            .expect("published once the broker took the connection")
            .unwrap();
    }

    #[tokio::test]
    async fn a_publish_without_a_broker_fails_and_one_once_it_is_up_goes_through() {
        let addr = nobody().await;
        let topic = topic(addr);
        let started = tokio::time::Instant::now();
        let err = topic.publish(message(3), None).await.unwrap_err();
        assert!(started.elapsed() >= CONNECT_WAIT, "{:?}", started.elapsed());
        assert!(err.to_string().contains(&addr.to_string()), "{err}");

        // The broker comes up while the next publish waits for it.
        let (answer, answers) = mpsc::unbounded_channel::<(i32, &'static [u8])>();
        answer.send((0, b"OK")).unwrap();
        let publish = topic.publish(message(3), None);
        let up = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            fake_nsqd_on(
                tokio::net::TcpListener::bind(addr).await.unwrap(),
                answers,
                0,
            );
            std::future::pending::<()>().await
        };
        tokio::select! {
            published = publish => { published.unwrap(); }
            _ = up => unreachable!(),
        }
    }

    #[tokio::test]
    async fn a_publish_goes_to_another_broker_while_one_is_down() {
        let (answer, answers) = mpsc::unbounded_channel();
        let topic = topic_on(&[nobody().await, fake_nsqd(answers).await]);
        for _ in 0..4 {
            answer.send((0, b"OK")).unwrap();
            let started = tokio::time::Instant::now();
            tokio::time::timeout(Duration::from_secs(5), topic.publish(message(3), None))
                .await
                .expect("answered")
                .unwrap();
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "{:?}",
                started.elapsed()
            );
        }
    }

    #[tokio::test]
    async fn a_broker_that_goes_away_fails_what_it_had_and_takes_publishes_once_back() {
        // A broker that closes its one connection on the first PUB, and is
        // then gone.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (answer, mut answers) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            drop(listener);
            serve(stream, &mut answers, &mut 0usize).await;
        });
        let topic = topic(addr);
        answer.send(CLOSE).unwrap();
        // Unacknowledged, and sent again only once a broker is connected,
        // which none is for as long as a publish waits for one.
        let started = tokio::time::Instant::now();
        let err = tokio::time::timeout(CONNECT_WAIT * 2, topic.publish(message(3), None))
            .await
            .expect("answered")
            .unwrap_err();
        assert!(started.elapsed() >= CONNECT_WAIT, "{:?}", started.elapsed());
        assert!(err.to_string().contains("may or may not"), "{err}");

        // Back: publishes go through again.
        let (answer, answers) = mpsc::unbounded_channel::<(i32, &'static [u8])>();
        fake_nsqd_on(
            tokio::net::TcpListener::bind(addr).await.unwrap(),
            answers,
            0,
        );
        answer.send((0, b"OK")).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while topic.publish(message(3), None).await.is_err() {}
        })
        .await
        .expect("published once the broker is back");
    }

    #[test]
    fn a_batch_is_cut_into_mpubs_by_its_encoded_size() {
        // Control characters are escaped six times their size in the
        // envelope: 3 MiB as given, 18 MiB encoded.
        let message = || MessageData {
            attrs: HashMap::from([("a".to_string(), "\u{1}".repeat(1024 * 1024))]),
            raw_body: b"null".to_vec(),
        };
        let encoded: Encoded = (0..3).map(|_| (encode(message(), None), None)).collect();
        assert_eq!(mpub_runs(&encoded), vec![0..2, 2..3]);
    }

    #[test]
    fn a_message_larger_than_the_broker_takes_is_refused() {
        let (_, bytes) = encode(message(1024), None).unwrap();
        let envelope = bytes.len() - 1024;
        assert!(encode(message(MAX_MESSAGE_SIZE - envelope), None).is_ok());
        let err = encode(message(MAX_MESSAGE_SIZE - envelope + 1), None).unwrap_err();
        assert!(err.to_string().contains("10 MiB"), "{err}");
    }

    #[test]
    fn a_message_carries_its_ordering_key_only_when_it_has_one() {
        let (_, bytes) = encode(message(1), Some("cart-1".into())).unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(envelope["ordering_key"], "cart-1");
        let (_, bytes) = encode(message(1), None).unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(envelope.get("ordering_key").is_none());
        // What an older publisher wrote is read as it was.
        let old: EncodedMessage =
            serde_json::from_slice(br#"{"id":"x","attrs":{},"body":null}"#).unwrap();
        assert_eq!(old.ordering_key, None);
    }
}
