//! A producer: publishes to one nsqd, each answered once the broker has
//! acknowledged it.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::conn::Connection;
use crate::protocol::{Command, Frame, is_fatal, is_store_failure};
use crate::{Backoff, InvalidName, Task};

/// How long a publish may go unacknowledged before the connection is taken
/// to be stuck, and is made anew: as v1.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

/// The most publishes sent and not yet acknowledged on a connection: as v1.
/// More wait to be sent.
const MAX_IN_FLIGHT: usize = 1024;

/// Why a publish failed.
#[derive(Debug, Clone, thiserror::Error)]
pub enum PublishError {
    /// Not published, and safe to publish again: nothing was sent, or the
    /// broker closed the connection after refusing an earlier message,
    /// before it read this one.
    #[error("not connected to the NSQ broker at {addr}: {reason}")]
    NotSent { addr: String, reason: String },

    /// The broker refused it.
    #[error("the NSQ broker at {addr} refused the message: {reason}")]
    Refused { addr: String, reason: String },

    /// The broker failed to store it, as when it is shutting down or cannot
    /// write: not published, or for an MPUB perhaps in part, and another
    /// broker may take it.
    #[error("the NSQ broker at {addr} failed to store the message: {reason}")]
    Failed { addr: String, reason: String },

    /// Sent, and not acknowledged: it may or may not have been published.
    #[error(
        "the NSQ broker at {addr} did not acknowledge the message, which may or may not \
         have been published: {reason}"
    )]
    Unanswered { addr: String, reason: String },

    /// The topic is not one NSQ takes: nothing was sent.
    #[error(transparent)]
    InvalidTopic(#[from] InvalidName),

    /// No broker was connected to take it, for as long as it waited.
    #[error("not connected to {brokers} (waited {waited:?} for a connection)")]
    NotConnected { brokers: String, waited: Duration },
}

/// A message, or an MPUB's messages, to send, and who to answer.
struct Request {
    cmd: Command,
    resp: oneshot::Sender<Result<(), PublishError>>,
}

/// Publishes to one nsqd. It connects in the background, and again whenever
/// the connection ends, for as long as it is kept; meanwhile a publish fails
/// at once, [`PublishError::NotSent`].
pub struct Producer {
    addr: String,
    requests: mpsc::Sender<Request>,
    connected: watch::Receiver<bool>,
    _task: Task,
}

impl std::fmt::Debug for Producer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Producer")
            .field("addr", &self.addr)
            .field("connected", &self.is_connected())
            .finish()
    }
}

impl Producer {
    /// A producer for the nsqd at `addr`, `host:port`.
    pub fn new(addr: impl Into<String>) -> Producer {
        Self::notifying(addr.into(), None)
    }

    /// A producer that notifies `on_connect`'s waiters each time it connects.
    pub(crate) fn notifying(addr: String, on_connect: Option<Arc<Notify>>) -> Producer {
        let (tx, rx) = mpsc::channel(64);
        let (connected_tx, connected) = watch::channel(false);
        let task = Task::spawn(run(addr.clone(), rx, connected_tx, on_connect));
        Producer {
            addr,
            requests: tx,
            connected,
            _task: task,
        }
    }

    /// The nsqd's address.
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Whether it is connected: a publish now is sent.
    pub fn is_connected(&self) -> bool {
        *self.connected.borrow()
    }

    /// Changes as it connects and the connection ends.
    pub fn connected(&self) -> watch::Receiver<bool> {
        self.connected.clone()
    }

    /// Publishes a message with a PUB.
    pub async fn publish(&self, topic: &str, body: Bytes) -> Result<(), PublishError> {
        InvalidName::check(topic)?;
        self.send(Command::Pub {
            topic: topic.to_string(),
            body,
        })
        .await
    }

    /// Publishes messages with one MPUB, which the broker takes or refuses
    /// whole.
    pub async fn publish_multiple(
        &self,
        topic: &str,
        bodies: Vec<Bytes>,
    ) -> Result<(), PublishError> {
        InvalidName::check(topic)?;
        self.send(Command::Mpub {
            topic: topic.to_string(),
            messages: bodies,
        })
        .await
    }

    pub(crate) async fn send(&self, cmd: Command) -> Result<(), PublishError> {
        let (resp, answer) = oneshot::channel();
        if self.requests.send(Request { cmd, resp }).await.is_err() {
            return Err(PublishError::NotSent {
                addr: self.addr.clone(),
                reason: "the producer stopped".into(),
            });
        }
        answer.await.unwrap_or_else(|_| {
            Err(PublishError::Unanswered {
                addr: self.addr.clone(),
                reason: "the producer stopped".into(),
            })
        })
    }
}

/// Connects, serves publishes, and connects again once the connection ends,
/// until the producer is dropped.
async fn run(
    addr: String,
    mut requests: mpsc::Receiver<Request>,
    connected: watch::Sender<bool>,
    on_connect: Option<Arc<Notify>>,
) {
    let mut backoff = Backoff::new();
    // Whether it has said it is not connected, and not yet that it is.
    let mut warned = false;
    loop {
        let open = Connection::open(&addr);
        tokio::pin!(open);
        let opened = loop {
            tokio::select! {
                opened = &mut open => break opened,
                req = requests.recv() => match req {
                    Some(req) => not_sent(req, &addr, "connecting"),
                    None => return,
                },
            }
        };
        let lasted = match opened {
            Ok(mut conn) => {
                if warned {
                    tracing::info!("connected to the NSQ broker at {addr} again");
                }
                connected.send_replace(true);
                if let Some(notify) = &on_connect {
                    notify.notify_waiters();
                }
                let started = Instant::now();
                let ended = serve(&addr, &mut conn, &mut requests).await;
                connected.send_replace(false);
                let Some(reason) = ended else {
                    return;
                };
                tracing::warn!(
                    "lost the connection to the NSQ broker at {addr}, connecting again: {reason}"
                );
                warned = true;
                Some(started.elapsed())
            }
            Err(reason) => {
                if !warned {
                    tracing::warn!(
                        "cannot connect to the NSQ broker at {addr}, trying again: {reason}"
                    );
                    warned = true;
                } else {
                    tracing::debug!("cannot connect to the NSQ broker at {addr}: {reason}");
                }
                None
            }
        };

        let wait = tokio::time::sleep(backoff.after(lasted));
        tokio::pin!(wait);
        loop {
            tokio::select! {
                _ = &mut wait => break,
                req = requests.recv() => match req {
                    Some(req) => not_sent(req, &addr, "not connected"),
                    None => return,
                },
            }
        }
    }
}

fn not_sent(req: Request, addr: &str, reason: &str) {
    _ = req.resp.send(Err(PublishError::NotSent {
        addr: addr.to_string(),
        reason: reason.to_string(),
    }));
}

/// Sends publishes on `conn` and answers them as the broker does, until the
/// connection ends: why it did. `None` once the producer is dropped.
async fn serve(
    addr: &str,
    conn: &mut Connection,
    requests: &mut mpsc::Receiver<Request>,
) -> Option<String> {
    // Publishes sent, in order, with when: the broker answers each in turn.
    let mut waiting: VecDeque<(oneshot::Sender<Result<(), PublishError>>, Instant)> =
        VecDeque::new();
    // The broker refused a message with a fatal error, and has answered
    // nothing since: nsqd then closes the connection without reading on.
    let mut refused_fatally = false;
    let reason = loop {
        let oldest = waiting.front().map(|(_, sent)| *sent + ANSWER_TIMEOUT);
        tokio::select! {
            req = requests.recv(), if waiting.len() < MAX_IN_FLIGHT => {
                // `None` once the producer is dropped.
                let req = req?;
                // Those queued meanwhile go with it, in one write.
                let sent = Instant::now();
                conn.queue(&req.cmd);
                waiting.push_back((req.resp, sent));
                while waiting.len() < MAX_IN_FLIGHT {
                    let Ok(req) = requests.try_recv() else {
                        break;
                    };
                    conn.queue(&req.cmd);
                    waiting.push_back((req.resp, sent));
                }
                if let Err(reason) = conn.flush().await {
                    break reason;
                }
            }
            frame = conn.recv() => {
                let frame = match frame {
                    Ok(frame) => frame,
                    Err(reason) => break reason,
                };
                if conn.heartbeat(&frame) {
                    if let Err(reason) = conn.flush().await {
                        break reason;
                    }
                    continue;
                }
                match frame {
                    Frame::Response(data) if data.as_ref() == b"OK" => {
                        refused_fatally = false;
                        if let Some((resp, _)) = waiting.pop_front() {
                            _ = resp.send(Ok(()));
                        }
                    }
                    // nsqd answers a publish with OK or an error: anything
                    // else acknowledges nothing, and the connection is made
                    // anew, the publishes waiting left unanswered.
                    Frame::Response(data) => {
                        refused_fatally = false;
                        break format!(
                            "it answered a publish with {:?}, not OK",
                            String::from_utf8_lossy(&data)
                        );
                    }
                    Frame::Error(err) => {
                        refused_fatally = is_fatal(&err);
                        if let Some((resp, _)) = waiting.pop_front() {
                            let (addr, reason) =
                                (addr.to_string(), String::from_utf8_lossy(&err).into_owned());
                            _ = resp.send(Err(if is_store_failure(&err) {
                                PublishError::Failed { addr, reason }
                            } else {
                                PublishError::Refused { addr, reason }
                            }));
                        }
                    }
                    Frame::Message(_) => {}
                }
            }
            _ = tokio::time::sleep_until(oldest.unwrap_or_else(Instant::now)), if oldest.is_some() => {
                break format!("it acknowledged nothing for {ANSWER_TIMEOUT:?}");
            }
        }
    };
    for (resp, _) in waiting.drain(..) {
        _ = resp.send(Err(if refused_fatally {
            PublishError::NotSent {
                addr: addr.to_string(),
                reason: "the broker closed the connection after refusing an earlier \
                         message, before it read this one"
                    .into(),
            }
        } else {
            PublishError::Unanswered {
                addr: addr.to_string(),
                reason: reason.clone(),
            }
        }));
    }
    Some(reason)
}
