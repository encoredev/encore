//! A connection to one nsqd, past its handshake: what a producer and a
//! consumer have in common.

use std::time::Duration;

use bytes::{Bytes, BytesMut};
use serde::Deserialize;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::sync::mpsc;

use crate::Task;
use crate::protocol::{Command, Frame, HEARTBEAT, MAGIC_V2};

/// How long connecting, the handshake included, may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a write may take: one that takes longer is to a broker that has
/// stopped reading.
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the broker is asked to send a heartbeat when it has sent nothing
/// else. nsqd's default is 30 seconds.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// How long a connection may go without a frame before it is taken to be
/// gone: two heartbeats missed, and a little.
const READ_TIMEOUT: Duration = Duration::from_secs(35);

/// The largest RDY count a broker takes, when it does not say: nsqd's.
const DEFAULT_MAX_RDY_COUNT: u32 = 2500;

/// A connection past its handshake. Its frames are read by a task of its
/// own, so that waiting for one never loses part of it.
pub(crate) struct Connection {
    writer: OwnedWriteHalf,
    /// The frames read, until the connection ends: then why it did.
    frames: mpsc::UnboundedReceiver<Result<Frame, String>>,
    _reader: Task,
    /// The largest RDY count the broker takes.
    pub max_rdy_count: u32,
    buf: BytesMut,
}

impl Connection {
    /// Connects to the nsqd at `addr` and introduces itself.
    pub async fn open(addr: &str) -> Result<Connection, String> {
        let open = async {
            let stream = TcpStream::connect(addr)
                .await
                .map_err(|e| format!("connecting failed: {e}"))?;
            _ = stream.set_nodelay(true);
            let (rd, mut writer) = stream.into_split();
            let mut rd = BufReader::new(rd);

            let mut buf = BytesMut::from(&MAGIC_V2[..]);
            Command::Identify(identify()).encode(&mut buf);
            writer
                .write_all(&buf)
                .await
                .map_err(|e| format!("introducing itself failed: {e}"))?;
            let max_rdy_count = match Frame::read(&mut rd)
                .await
                .map_err(|e| format!("introducing itself failed: {e}"))?
            {
                Frame::Response(data) => negotiated(&data)?,
                Frame::Error(err) => {
                    return Err(format!(
                        "the broker refused the client: {}",
                        String::from_utf8_lossy(&err)
                    ));
                }
                Frame::Message(_) => return Err("the broker sent a message unasked".into()),
            };
            Ok((rd, writer, max_rdy_count))
        };
        let (mut rd, writer, max_rdy_count) =
            tokio::time::timeout(CONNECT_TIMEOUT, open)
                .await
                .map_err(|_| format!("connecting took more than {CONNECT_TIMEOUT:?}"))??;

        let (tx, frames) = mpsc::unbounded_channel();
        let reader = Task::spawn(async move {
            loop {
                let ended = match tokio::time::timeout(READ_TIMEOUT, Frame::read(&mut rd)).await {
                    Ok(Ok(frame)) => {
                        if tx.send(Ok(frame)).is_err() {
                            return;
                        }
                        continue;
                    }
                    Ok(Err(crate::protocol::Error::Io(e)))
                        if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                    {
                        "the broker closed the connection".to_string()
                    }
                    Ok(Err(e)) => format!("reading from the broker failed: {e}"),
                    Err(_) => format!("the broker sent nothing for {READ_TIMEOUT:?}"),
                };
                _ = tx.send(Err(ended));
                return;
            }
        });
        Ok(Connection {
            writer,
            frames,
            _reader: reader,
            max_rdy_count,
            buf: BytesMut::new(),
        })
    }

    /// Queues a command, to be sent with [`Connection::flush`].
    pub fn queue(&mut self, cmd: &Command) {
        cmd.encode(&mut self.buf);
    }

    /// Sends what is queued.
    pub async fn flush(&mut self) -> Result<(), String> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let buf = self.buf.split();
        match tokio::time::timeout(WRITE_TIMEOUT, self.writer.write_all(&buf)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(format!("writing to the broker failed: {e}")),
            Err(_) => Err(format!(
                "writing to the broker took more than {WRITE_TIMEOUT:?}"
            )),
        }
    }

    /// Sends one command.
    pub async fn send(&mut self, cmd: &Command) -> Result<(), String> {
        self.queue(cmd);
        self.flush().await
    }

    /// The next frame, heartbeats included; an error once the connection has
    /// ended. Cancel safe: in a `select!`, nothing is lost. A heartbeat is
    /// the caller's to answer, with [`Connection::heartbeat`].
    pub async fn recv(&mut self) -> Result<Frame, String> {
        match self.frames.recv().await {
            Some(Ok(frame)) => Ok(frame),
            Some(Err(ended)) => Err(ended),
            None => Err("the connection ended".into()),
        }
    }

    /// Whether `frame` is a heartbeat, which [`Connection::queue`]s its
    /// answer: a NOP.
    pub fn heartbeat(&mut self, frame: &Frame) -> bool {
        let is = matches!(frame, Frame::Response(data) if data == HEARTBEAT);
        if is {
            self.queue(&Command::Nop);
        }
        is
    }

    /// The next frame but a heartbeat, which is answered; an error once the
    /// connection has ended. Not cancel safe.
    pub async fn next(&mut self) -> Result<Frame, String> {
        loop {
            let frame = self.recv().await?;
            if self.heartbeat(&frame) {
                self.flush().await?;
                continue;
            }
            return Ok(frame);
        }
    }

    /// Sends a command the broker answers, such as SUB: its answer.
    pub async fn request(&mut self, cmd: &Command) -> Result<Bytes, String> {
        self.send(cmd).await?;
        match self.next().await? {
            Frame::Response(data) => Ok(data),
            Frame::Error(err) => Err(String::from_utf8_lossy(&err).into_owned()),
            Frame::Message(_) => Err("the broker sent a message unasked".into()),
        }
    }
}

/// The IDENTIFY body: what the broker is told of the client.
fn identify() -> Bytes {
    let hostname = std::env::var("HOSTNAME").unwrap_or_else(|_| "encore".to_string());
    let body = serde_json::json!({
        "client_id": hostname,
        "hostname": hostname,
        "user_agent": concat!("encore-nsq/", env!("CARGO_PKG_VERSION")),
        "feature_negotiation": true,
        "heartbeat_interval": HEARTBEAT_INTERVAL.as_millis() as u64,
    });
    Bytes::from(serde_json::to_vec(&body).expect("JSON"))
}

/// The broker's answer to IDENTIFY: the largest RDY count it takes.
fn negotiated(data: &[u8]) -> Result<u32, String> {
    #[derive(Deserialize)]
    struct Negotiated {
        max_rdy_count: Option<i64>,
        #[serde(default)]
        auth_required: bool,
    }
    if data == b"OK" {
        return Ok(DEFAULT_MAX_RDY_COUNT);
    }
    let negotiated: Negotiated = serde_json::from_slice(data)
        .map_err(|e| format!("the broker's answer to IDENTIFY is not JSON: {e}"))?;
    if negotiated.auth_required {
        return Err("the broker requires AUTH, which Encore does not support".into());
    }
    Ok(negotiated
        .max_rdy_count
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_RDY_COUNT))
}
