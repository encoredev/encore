//! The NSQ TCP protocol, as both of its sides speak it: a client encodes
//! [`Command`]s and reads [`Frame`]s, and a broker (the local one in
//! `encore-infra-emu`) reads commands and encodes frames. One codec for both,
//! so the two cannot drift apart.
//!
//! See <https://nsq.io/clients/tcp_protocol_spec.html>. All integers on the
//! wire are big-endian. Commands are newline-terminated lines, optionally
//! followed by a length-prefixed binary body. Frames are
//! `[4-byte size][4-byte frame type][data]`, where `size` counts the frame
//! type plus data.

use bytes::{Buf, BufMut, Bytes, BytesMut};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt};

/// The protocol version magic a client sends immediately on connecting.
pub const MAGIC_V2: &[u8; 4] = b"  V2";

/// Frame types (the second field of every frame).
pub const FRAME_TYPE_RESPONSE: i32 = 0;
pub const FRAME_TYPE_ERROR: i32 = 1;
pub const FRAME_TYPE_MESSAGE: i32 = 2;

/// The response a broker sends when it has sent nothing else for a while. A
/// client answers it with a NOP.
pub const HEARTBEAT: &[u8] = b"_heartbeat_";

// Error codes. A broker closes the connection after a fatal one: all but
// E_FIN_FAILED, E_REQ_FAILED and E_TOUCH_FAILED.
pub const E_INVALID: &str = "E_INVALID";
pub const E_BAD_BODY: &str = "E_BAD_BODY";
pub const E_BAD_TOPIC: &str = "E_BAD_TOPIC";
pub const E_BAD_CHANNEL: &str = "E_BAD_CHANNEL";
pub const E_BAD_MESSAGE: &str = "E_BAD_MESSAGE";
pub const E_PUB_FAILED: &str = "E_PUB_FAILED";
pub const E_MPUB_FAILED: &str = "E_MPUB_FAILED";
pub const E_FIN_FAILED: &str = "E_FIN_FAILED";
pub const E_REQ_FAILED: &str = "E_REQ_FAILED";
pub const E_TOUCH_FAILED: &str = "E_TOUCH_FAILED";
pub const E_AUTH_DISABLED: &str = "E_AUTH_DISABLED";

/// Whether an error frame's code says the broker failed to store a publish,
/// rather than refused it: it is shutting down, or cannot write. Another
/// broker may take it.
pub fn is_store_failure(error: &[u8]) -> bool {
    let code = error.split(|&b| b == b' ').next().unwrap_or_default();
    [E_PUB_FAILED, E_MPUB_FAILED]
        .iter()
        .any(|c| c.as_bytes() == code)
}

/// Whether an error frame's code is one a broker closes the connection after.
pub fn is_fatal(error: &[u8]) -> bool {
    let code = error.split(|&b| b == b' ').next().unwrap_or_default();
    ![E_FIN_FAILED, E_REQ_FAILED, E_TOUCH_FAILED]
        .iter()
        .any(|c| c.as_bytes() == code)
}

/// A generous cap on a single length-prefixed body or frame, to avoid
/// allocating on garbage input. An MPUB's batch is one body.
pub const MAX_BODY_SIZE: usize = 64 * 1024 * 1024;

/// What reading or writing the protocol failed with.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Input that is not the protocol. Carries the error code a broker
    /// reports back (`E_INVALID`, `E_BAD_BODY`, ...).
    #[error("protocol error: {0}")]
    Protocol(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// A 16-byte ASCII-hex message ID, as a message frame carries it and
/// `FIN`/`REQ`/`TOUCH` name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MsgId(pub [u8; 16]);

impl MsgId {
    /// An ID made of a 64-bit counter, as zero-padded hex: a broker's way to
    /// number its messages. A `u64` is exactly 16 hex digits.
    pub fn from_counter(n: u64) -> Self {
        let s = format!("{n:016x}");
        let mut id = [0u8; 16];
        id.copy_from_slice(s.as_bytes());
        MsgId(id)
    }

    /// Parses a 16-byte ID; `None` if it is the wrong length.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let arr: [u8; 16] = bytes.try_into().ok()?;
        Some(MsgId(arr))
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// The counter an ID was made of with [`MsgId::from_counter`].
    pub fn seq(&self) -> Option<u64> {
        u64::from_str_radix(std::str::from_utf8(&self.0).ok()?, 16).ok()
    }
}

impl std::fmt::Display for MsgId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&String::from_utf8_lossy(&self.0))
    }
}

/// A message as a message frame carries it: one delivery attempt.
#[derive(Debug, Clone)]
pub struct Message {
    pub id: MsgId,
    pub body: Bytes,
    /// When it was published, in nanoseconds since the Unix epoch.
    pub timestamp: i64,
    /// Its delivery attempt: 1 on the first delivery.
    pub attempts: u16,
}

/// A command a client sends.
#[derive(Debug, Clone)]
pub enum Command {
    Identify(Bytes),
    Sub {
        topic: String,
        channel: String,
    },
    Pub {
        topic: String,
        body: Bytes,
    },
    Mpub {
        topic: String,
        messages: Vec<Bytes>,
    },
    Dpub {
        topic: String,
        delay_ms: u64,
        body: Bytes,
    },
    Rdy(i64),
    Fin(MsgId),
    Req {
        id: MsgId,
        delay_ms: u64,
    },
    Touch(MsgId),
    Cls,
    Nop,
    Auth(Bytes),
}

impl Command {
    /// Appends the command as it is sent.
    pub fn encode(&self, out: &mut BytesMut) {
        fn line(out: &mut BytesMut, parts: &[&[u8]]) {
            for (i, part) in parts.iter().enumerate() {
                if i > 0 {
                    out.put_u8(b' ');
                }
                out.put_slice(part);
            }
            out.put_u8(b'\n');
        }
        fn body(out: &mut BytesMut, body: &[u8]) {
            out.put_u32(body.len() as u32);
            out.put_slice(body);
        }
        match self {
            Command::Identify(data) => {
                line(out, &[b"IDENTIFY"]);
                body(out, data);
            }
            Command::Sub { topic, channel } => {
                line(out, &[b"SUB", topic.as_bytes(), channel.as_bytes()]);
            }
            Command::Pub { topic, body: data } => {
                line(out, &[b"PUB", topic.as_bytes()]);
                body(out, data);
            }
            Command::Mpub { topic, messages } => {
                line(out, &[b"MPUB", topic.as_bytes()]);
                let size: usize = 4 + messages.iter().map(|m| 4 + m.len()).sum::<usize>();
                out.put_u32(size as u32);
                out.put_u32(messages.len() as u32);
                for m in messages {
                    body(out, m);
                }
            }
            Command::Dpub {
                topic,
                delay_ms,
                body: data,
            } => {
                let delay = delay_ms.to_string();
                line(out, &[b"DPUB", topic.as_bytes(), delay.as_bytes()]);
                body(out, data);
            }
            Command::Rdy(count) => line(out, &[b"RDY", count.to_string().as_bytes()]),
            Command::Fin(id) => line(out, &[b"FIN", id.as_bytes()]),
            Command::Req { id, delay_ms } => line(
                out,
                &[b"REQ", id.as_bytes(), delay_ms.to_string().as_bytes()],
            ),
            Command::Touch(id) => line(out, &[b"TOUCH", id.as_bytes()]),
            Command::Cls => line(out, &[b"CLS"]),
            Command::Nop => line(out, &[b"NOP"]),
            Command::Auth(secret) => {
                line(out, &[b"AUTH"]);
                body(out, secret);
            }
        }
    }
}

/// Returns whether `name` is a valid topic or channel name: `[.a-zA-Z0-9_-]`,
/// allowing a trailing `#ephemeral` marker, 1..=64 bytes in all, the marker
/// included, as nsqd counts them.
pub fn valid_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let base = name.strip_suffix("#ephemeral").unwrap_or(name);
    !base.is_empty()
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn invalid() -> Error {
    Error::Protocol(E_INVALID.to_string())
}

/// Reads a length-prefixed binary body: `[4-byte size][size bytes]`.
async fn read_body<R: AsyncRead + Unpin>(r: &mut R) -> Result<Bytes> {
    let size = r.read_u32().await? as usize;
    if size > MAX_BODY_SIZE {
        return Err(Error::Protocol(E_BAD_MESSAGE.to_string()));
    }
    let mut buf = vec![0u8; size];
    r.read_exact(&mut buf).await?;
    Ok(Bytes::from(buf))
}

/// Reads and parses the next command from `r`, or `Ok(None)` at end of
/// stream.
///
/// Returns [`Error::Protocol`] for unparseable input, which the caller should
/// treat as fatal, since the stream can no longer be reliably framed, and
/// [`Error::Io`] on transport errors.
pub async fn read_command<R: AsyncBufRead + Unpin>(r: &mut R) -> Result<Option<Command>> {
    let mut line = Vec::new();
    let n = r.read_until(b'\n', &mut line).await?;
    if n == 0 {
        return Ok(None);
    }
    while matches!(line.last(), Some(b'\n' | b'\r')) {
        line.pop();
    }
    let line = std::str::from_utf8(&line).map_err(|_| invalid())?;
    let parts: Vec<&str> = line.split_whitespace().collect();
    let cmd = *parts.first().ok_or_else(invalid)?;

    let parsed = match cmd {
        "IDENTIFY" => Command::Identify(read_body(r).await?),
        "AUTH" => Command::Auth(read_body(r).await?),
        "NOP" => Command::Nop,
        "CLS" => Command::Cls,
        "SUB" => {
            let [_, topic, channel] = parts.as_slice() else {
                return Err(invalid());
            };
            Command::Sub {
                topic: topic.to_string(),
                channel: channel.to_string(),
            }
        }
        "PUB" => {
            let [_, topic] = parts.as_slice() else {
                return Err(invalid());
            };
            Command::Pub {
                topic: topic.to_string(),
                body: read_body(r).await?,
            }
        }
        "MPUB" => {
            let [_, topic] = parts.as_slice() else {
                return Err(invalid());
            };
            Command::Mpub {
                topic: topic.to_string(),
                messages: read_mpub_body(r).await?,
            }
        }
        "DPUB" => {
            let [_, topic, delay] = parts.as_slice() else {
                return Err(invalid());
            };
            let delay_ms = delay.parse::<u64>().map_err(|_| invalid())?;
            Command::Dpub {
                topic: topic.to_string(),
                delay_ms,
                body: read_body(r).await?,
            }
        }
        "RDY" => {
            let [_, count] = parts.as_slice() else {
                return Err(invalid());
            };
            Command::Rdy(count.parse::<i64>().map_err(|_| invalid())?)
        }
        "FIN" => {
            let [_, id] = parts.as_slice() else {
                return Err(invalid());
            };
            Command::Fin(MsgId::parse(id.as_bytes()).ok_or_else(invalid)?)
        }
        "REQ" => {
            let [_, id, delay] = parts.as_slice() else {
                return Err(invalid());
            };
            Command::Req {
                id: MsgId::parse(id.as_bytes()).ok_or_else(invalid)?,
                delay_ms: delay.parse::<u64>().map_err(|_| invalid())?,
            }
        }
        "TOUCH" => {
            let [_, id] = parts.as_slice() else {
                return Err(invalid());
            };
            Command::Touch(MsgId::parse(id.as_bytes()).ok_or_else(invalid)?)
        }
        _ => return Err(invalid()),
    };
    Ok(Some(parsed))
}

/// Parses an MPUB body: `[4-byte total size][4-byte count][[4-byte size][data]]*`.
async fn read_mpub_body<R: AsyncRead + Unpin>(r: &mut R) -> Result<Vec<Bytes>> {
    let mut body = read_body(r).await?;
    if body.remaining() < 4 {
        return Err(Error::Protocol(E_BAD_BODY.to_string()));
    }
    let count = body.get_u32() as usize;
    let mut messages = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        if body.remaining() < 4 {
            return Err(Error::Protocol(E_BAD_BODY.to_string()));
        }
        let size = body.get_u32() as usize;
        if body.remaining() < size {
            return Err(Error::Protocol(E_BAD_BODY.to_string()));
        }
        messages.push(body.copy_to_bytes(size));
    }
    Ok(messages)
}

/// A frame a broker sends.
#[derive(Debug, Clone)]
pub enum Frame {
    Response(Bytes),
    Error(Bytes),
    Message(Message),
}

impl Frame {
    pub fn ok() -> Frame {
        Frame::Response(Bytes::from_static(b"OK"))
    }

    pub fn response_str(s: impl Into<String>) -> Frame {
        Frame::Response(Bytes::from(s.into()))
    }

    pub fn error(code: &str) -> Frame {
        Frame::Error(Bytes::from(code.to_string()))
    }

    /// Encodes the frame into its on-the-wire bytes.
    pub fn encode(&self) -> Vec<u8> {
        let (frame_type, data): (i32, Vec<u8>) = match self {
            Frame::Response(d) => (FRAME_TYPE_RESPONSE, d.to_vec()),
            Frame::Error(d) => (FRAME_TYPE_ERROR, d.to_vec()),
            Frame::Message(m) => (FRAME_TYPE_MESSAGE, encode_message(m)),
        };
        let size = (4 + data.len()) as u32;
        let mut out = Vec::with_capacity(8 + data.len());
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&frame_type.to_be_bytes());
        out.extend_from_slice(&data);
        out
    }

    /// Reads the next frame from `r`.
    pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> Result<Frame> {
        let size = r.read_u32().await? as usize;
        if !(4..=MAX_BODY_SIZE).contains(&size) {
            return Err(Error::Protocol(format!("a frame of {size} bytes")));
        }
        let frame_type = r.read_i32().await?;
        let mut data = vec![0u8; size - 4];
        r.read_exact(&mut data).await?;
        let mut data = Bytes::from(data);
        match frame_type {
            FRAME_TYPE_RESPONSE => Ok(Frame::Response(data)),
            FRAME_TYPE_ERROR => Ok(Frame::Error(data)),
            FRAME_TYPE_MESSAGE => {
                if data.len() < 26 {
                    return Err(Error::Protocol(format!(
                        "a message frame of {} bytes",
                        data.len()
                    )));
                }
                let timestamp = data.get_i64();
                let attempts = data.get_u16();
                let id = MsgId::parse(&data.split_to(16)).expect("16 bytes");
                Ok(Frame::Message(Message {
                    id,
                    body: data,
                    timestamp,
                    attempts,
                }))
            }
            other => Err(Error::Protocol(format!("a frame of type {other}"))),
        }
    }
}

/// Encodes a message frame's data: `[8-byte ts][2-byte attempts][16-byte id][body]`.
fn encode_message(m: &Message) -> Vec<u8> {
    let mut out = Vec::with_capacity(26 + m.body.len());
    out.extend_from_slice(&m.timestamp.to_be_bytes());
    out.extend_from_slice(&m.attempts.to_be_bytes());
    out.extend_from_slice(m.id.as_bytes());
    out.extend_from_slice(&m.body);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_at_most_64_bytes_with_its_ephemeral_marker() {
        assert!(valid_name("orders"));
        assert!(valid_name("orders#ephemeral"));
        assert!(valid_name(&"a".repeat(64)));
        assert!(valid_name(&format!("{}#ephemeral", "a".repeat(54))));
        assert!(!valid_name(&"a".repeat(65)));
        assert!(!valid_name(&format!("{}#ephemeral", "a".repeat(55))));
        assert!(!valid_name(""));
        assert!(!valid_name("#ephemeral"));
        assert!(!valid_name("orders/eu"));
    }

    async fn round_trip(cmd: Command) -> Command {
        let mut out = BytesMut::new();
        cmd.encode(&mut out);
        let mut r = tokio::io::BufReader::new(&out[..]);
        let read = read_command(&mut r).await.unwrap().unwrap();
        assert!(read_command(&mut r).await.unwrap().is_none(), "one command");
        read
    }

    #[tokio::test]
    async fn commands_read_back_as_they_were_encoded() {
        let id = MsgId::from_counter(42);
        let Command::Pub { topic, body } = round_trip(Command::Pub {
            topic: "orders".into(),
            body: Bytes::from_static(b"hi\nthere"),
        })
        .await
        else {
            panic!()
        };
        assert_eq!((topic.as_str(), &body[..]), ("orders", &b"hi\nthere"[..]));

        let Command::Mpub { messages, .. } = round_trip(Command::Mpub {
            topic: "orders".into(),
            messages: vec![
                Bytes::from_static(b"a"),
                Bytes::from_static(b""),
                Bytes::from_static(b"ccc"),
            ],
        })
        .await
        else {
            panic!()
        };
        assert_eq!(messages, vec![&b"a"[..], &b""[..], &b"ccc"[..]]);

        let Command::Req { id: read, delay_ms } =
            round_trip(Command::Req { id, delay_ms: 1500 }).await
        else {
            panic!()
        };
        assert_eq!((read, delay_ms), (id, 1500));
        assert!(matches!(round_trip(Command::Rdy(7)).await, Command::Rdy(7)));
        assert!(matches!(
            round_trip(Command::Sub {
                topic: "t".into(),
                channel: "c".into()
            })
            .await,
            Command::Sub { .. }
        ));
    }

    #[tokio::test]
    async fn frames_read_back_as_they_were_encoded() {
        let message = Message {
            id: MsgId::from_counter(7),
            body: Bytes::from_static(b"body"),
            timestamp: 1_700_000_000_000_000_000,
            attempts: 3,
        };
        let mut wire = Frame::Message(message.clone()).encode();
        wire.extend(Frame::ok().encode());
        wire.extend(Frame::error(E_BAD_TOPIC).encode());
        let mut r = &wire[..];
        let Frame::Message(read) = Frame::read(&mut r).await.unwrap() else {
            panic!()
        };
        assert_eq!(
            (read.id, read.body, read.timestamp, read.attempts),
            (
                message.id,
                message.body,
                message.timestamp,
                message.attempts
            )
        );
        assert!(matches!(Frame::read(&mut r).await.unwrap(), Frame::Response(d) if d == "OK"));
        assert!(matches!(Frame::read(&mut r).await.unwrap(), Frame::Error(d) if d == E_BAD_TOPIC));
    }

    #[test]
    fn only_fin_req_and_touch_failures_keep_the_connection() {
        assert!(!is_fatal(b"E_FIN_FAILED FIN 0000 failed"));
        assert!(!is_fatal(b"E_TOUCH_FAILED"));
        assert!(is_fatal(b"E_BAD_MESSAGE PUB invalid message body size 0"));
        assert!(is_fatal(b"E_INVALID"));
    }
}
