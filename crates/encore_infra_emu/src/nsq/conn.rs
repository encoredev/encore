//! Per-connection handling: the V2 handshake, command dispatch, and the writer
//! task that serializes all outgoing frames (command responses, delivered
//! messages, and heartbeats) onto the socket.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;

use super::Nsqd;
use super::channel::{ChannelEvent, ChannelHandle, ConsumerId};
use super::error::{Error, Result};
use super::protocol::{
    self, Command, E_AUTH_DISABLED, E_BAD_BODY, E_BAD_CHANNEL, E_BAD_MESSAGE, E_BAD_TOPIC,
    E_INVALID, E_PUB_FAILED, Frame, MAGIC_V2, MAX_RDY_COUNT, valid_name,
};

const DEFAULT_MSG_TIMEOUT_MS: i64 = 60_000;
const MAX_MSG_TIMEOUT_MS: i64 = 900_000;
const DEFAULT_HEARTBEAT_MS: i64 = 30_000;

/// Allocates a unique consumer id per connection.
fn next_conn_id() -> ConsumerId {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Whether the connection should keep running after a command.
enum Flow {
    Continue,
    Close,
}

/// Handles one client connection until it closes.
pub async fn handle_connection(stream: TcpStream, nsqd: Arc<Nsqd>) -> Result<()> {
    let _ = stream.set_nodelay(true);
    let (rd, wr) = stream.into_split();
    let mut rd = BufReader::new(rd);

    // Every client opens with the 4-byte protocol magic.
    let mut magic = [0u8; 4];
    rd.read_exact(&mut magic).await?;
    if &magic != MAGIC_V2 {
        return Err(Error::Protocol(E_INVALID.to_string()));
    }

    let (out_tx, out_rx) = mpsc::unbounded_channel::<Frame>();
    let heartbeat_ms = Arc::new(AtomicI64::new(DEFAULT_HEARTBEAT_MS));
    let writer = tokio::spawn(writer_task(wr, out_rx, heartbeat_ms.clone()));

    let mut conn = Conn {
        id: next_conn_id(),
        nsqd,
        out: out_tx,
        subscription: None,
        msg_timeout: Duration::from_millis(DEFAULT_MSG_TIMEOUT_MS as u64),
        heartbeat_ms,
    };

    loop {
        match protocol::read_command(&mut rd).await {
            Ok(Some(cmd)) => match conn.handle(cmd).await {
                Flow::Continue => {}
                Flow::Close => break,
            },
            Ok(None) => break, // clean EOF
            Err(Error::Protocol(code)) => {
                // Unframeable input: report it and close (we can't resync).
                conn.reply(Frame::error(&code));
                break;
            }
            Err(_) => break,
        }
    }

    // Deregister so the channel requeues our in-flight messages and the writer's
    // last sender drops, letting it finish.
    if let Some(h) = &conn.subscription {
        h.send(ChannelEvent::RemoveConsumer { id: conn.id });
    }
    drop(conn);
    let _ = writer.await;
    Ok(())
}

struct Conn {
    id: ConsumerId,
    nsqd: Arc<Nsqd>,
    out: mpsc::UnboundedSender<Frame>,
    subscription: Option<ChannelHandle>,
    msg_timeout: Duration,
    heartbeat_ms: Arc<AtomicI64>,
}

impl Conn {
    fn reply(&self, frame: Frame) {
        let _ = self.out.send(frame);
    }

    async fn handle(&mut self, cmd: Command) -> Flow {
        match cmd {
            Command::Identify(body) => self.handle_identify(body),
            Command::Sub { topic, channel } => self.handle_sub(topic, channel),
            Command::Pub { topic, body } => self.publish(topic, vec![body], None).await,
            Command::Mpub { topic, messages } => self.publish(topic, messages, None).await,
            Command::Dpub {
                topic,
                delay_ms,
                body,
            } => {
                self.publish(topic, vec![body], Some(Duration::from_millis(delay_ms)))
                    .await
            }
            Command::Rdy(count) => self.forward(ChannelEvent::Rdy { id: self.id, count }),
            Command::Fin(msg_id) => self.forward(ChannelEvent::Fin {
                id: self.id,
                msg_id,
            }),
            Command::Req {
                id: msg_id,
                delay_ms,
            } => self.forward(ChannelEvent::Req {
                id: self.id,
                msg_id,
                delay: Duration::from_millis(delay_ms),
            }),
            Command::Touch(msg_id) => self.forward(ChannelEvent::Touch {
                id: self.id,
                msg_id,
            }),
            Command::Nop => Flow::Continue,
            Command::Cls => {
                self.reply(Frame::response_str("CLOSE_WAIT"));
                Flow::Close
            }
            // We advertise auth_required:false, so AUTH should never arrive.
            Command::Auth(_) => {
                self.reply(Frame::error(E_AUTH_DISABLED));
                Flow::Continue
            }
        }
    }

    fn handle_sub(&mut self, topic: String, channel: String) -> Flow {
        if self.subscription.is_some() {
            self.reply(Frame::error(E_INVALID));
            return Flow::Continue;
        }
        if !valid_name(&topic) {
            self.reply(Frame::error(E_BAD_TOPIC));
            return Flow::Continue;
        }
        if !valid_name(&channel) {
            self.reply(Frame::error(E_BAD_CHANNEL));
            return Flow::Continue;
        }
        let handle = self
            .nsqd
            .get_or_create_topic(&topic)
            .get_or_create_channel(&channel);
        handle.send(ChannelEvent::AddConsumer {
            id: self.id,
            out: self.out.clone(),
            msg_timeout: self.msg_timeout,
        });
        self.subscription = Some(handle);
        self.reply(Frame::ok());
        Flow::Continue
    }

    /// Publishes one or more message bodies to a topic, optionally deferred,
    /// answering once they are stored. A message too large refuses the lot,
    /// as nsqd does, without closing the connection: the body has been read,
    /// so the stream is still in step.
    async fn publish(&self, topic: String, bodies: Vec<Bytes>, delay: Option<Duration>) -> Flow {
        if !valid_name(&topic) {
            self.reply(Frame::error(E_BAD_TOPIC));
            return Flow::Continue;
        }
        let messages = bodies
            .into_iter()
            .map(|body| (self.nsqd.describe(&body), body))
            .collect();
        match self
            .nsqd
            .get_or_create_topic(&topic)
            .publish(messages, delay)
            .await
        {
            Ok(_) => self.reply(Frame::ok()),
            Err(Error::TooLarge { .. }) => self.reply(Frame::error(E_BAD_MESSAGE)),
            Err(err) => {
                tracing::warn!("nsq: publish to {topic} failed: {err}");
                self.reply(Frame::error(E_PUB_FAILED));
            }
        }
        Flow::Continue
    }

    /// Forwards a consumer command to the subscribed channel. RDY/FIN/REQ/TOUCH
    /// before SUB are invalid. On success the channel emits no response; failures
    /// (e.g. FIN of an unknown message) are reported by the channel actor.
    fn forward(&self, ev: ChannelEvent) -> Flow {
        match &self.subscription {
            Some(h) => h.send(ev),
            None => self.reply(Frame::error(E_INVALID)),
        }
        Flow::Continue
    }

    fn handle_identify(&mut self, body: Bytes) -> Flow {
        #[derive(Deserialize, Default)]
        struct IdentifyBody {
            #[serde(default)]
            feature_negotiation: bool,
            heartbeat_interval: Option<i64>,
            msg_timeout: Option<i64>,
        }

        let ident: IdentifyBody = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => {
                self.reply(Frame::error(E_BAD_BODY));
                return Flow::Continue;
            }
        };

        if let Some(mt) = ident.msg_timeout
            && mt > 0
        {
            self.msg_timeout = Duration::from_millis(mt.clamp(1000, MAX_MSG_TIMEOUT_MS) as u64);
        }

        let heartbeat_ms = match ident.heartbeat_interval {
            Some(-1) => -1,            // disabled
            Some(v) if v >= 1000 => v, // honor client's request
            _ => DEFAULT_HEARTBEAT_MS, // absent or out of range
        };
        self.heartbeat_ms.store(heartbeat_ms, Ordering::Relaxed);

        if ident.feature_negotiation {
            let resp = serde_json::json!({
                "max_rdy_count": MAX_RDY_COUNT,
                "version": "1.2.1",
                "max_msg_timeout": MAX_MSG_TIMEOUT_MS,
                "msg_timeout": self.msg_timeout.as_millis() as i64,
                "tls_v1": false,
                "deflate": false,
                "deflate_level": 0,
                "max_deflate_level": 6,
                "snappy": false,
                "sample_rate": 0,
                "auth_required": false,
                "output_buffer_size": 16384,
                "output_buffer_timeout": 250,
                "heartbeat_interval": heartbeat_ms,
            });
            let bytes = serde_json::to_vec(&resp).unwrap_or_default();
            self.reply(Frame::Response(Bytes::from(bytes)));
        } else {
            self.reply(Frame::ok());
        }
        Flow::Continue
    }
}

/// Owns the write half and serializes all outgoing frames, emitting a heartbeat
/// after each period of write inactivity. Ends when every frame sender drops.
async fn writer_task(
    mut wr: tokio::net::tcp::OwnedWriteHalf,
    mut out_rx: mpsc::UnboundedReceiver<Frame>,
    heartbeat_ms: Arc<AtomicI64>,
) {
    loop {
        let hb = heartbeat_ms.load(Ordering::Relaxed);
        tokio::select! {
            biased;
            msg = out_rx.recv() => {
                match msg {
                    Some(frame) => {
                        if wr.write_all(&frame.encode()).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                }
            }
            _ = heartbeat_tick(hb) => {
                let frame = Frame::response_str("_heartbeat_").encode();
                if wr.write_all(&frame).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Resolves after `hb_ms` milliseconds, or never if heartbeats are disabled.
async fn heartbeat_tick(hb_ms: i64) {
    if hb_ms <= 0 {
        std::future::pending::<()>().await
    } else {
        tokio::time::sleep(Duration::from_millis(hb_ms as u64)).await
    }
}
