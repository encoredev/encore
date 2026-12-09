//! Frontend (client -> server) message parsing.
//!
//! `postgres-protocol`'s `frontend` module only *serializes* messages, so this
//! module provides the matching parser. It handles the query-phase tagged
//! message format `[tag: u8][len: i32][payload: len-4]`; the untagged startup /
//! SSL / cancel messages are handled separately (see [`crate::startup`]).

use bytes::{Buf, Bytes, BytesMut};
use postgres_protocol::Oid;

use crate::error::ParseError;

// Frontend message tags.
const TAG_QUERY: u8 = b'Q';
const TAG_PARSE: u8 = b'P';
const TAG_BIND: u8 = b'B';
const TAG_DESCRIBE: u8 = b'D';
const TAG_EXECUTE: u8 = b'E';
const TAG_CLOSE: u8 = b'C';
const TAG_SYNC: u8 = b'S';
const TAG_FLUSH: u8 = b'H';
const TAG_TERMINATE: u8 = b'X';
const TAG_COPY_DATA: u8 = b'd';
const TAG_COPY_DONE: u8 = b'c';
const TAG_COPY_FAIL: u8 = b'f';
const TAG_PASSWORD: u8 = b'p';

/// The target of a `Describe`/`Close` message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// A prepared statement (`'S'`).
    Statement,
    /// A portal (`'P'`).
    Portal,
    /// An unrecognized target byte.
    Unknown(u8),
}

impl Target {
    fn from_byte(b: u8) -> Target {
        match b {
            b'S' => Target::Statement,
            b'P' => Target::Portal,
            other => Target::Unknown(other),
        }
    }
}

/// A parsed frontend message.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    /// Simple-query protocol: `Query` (`'Q'`).
    Query(Query),
    /// Extended-query protocol: `Parse` (`'P'`).
    Parse(Parse),
    /// Extended-query protocol: `Bind` (`'B'`).
    Bind(Bind),
    /// Extended-query protocol: `Describe` (`'D'`).
    Describe(Describe),
    /// Extended-query protocol: `Execute` (`'E'`).
    Execute(Execute),
    /// Extended-query protocol: `Close` (`'C'`).
    Close(Close),
    /// `Sync` (`'S'`).
    Sync,
    /// `Flush` (`'H'`).
    Flush,
    /// `Terminate` (`'X'`).
    Terminate,
    /// `CopyData` (`'d'`).
    CopyData(Bytes),
    /// `CopyDone` (`'c'`).
    CopyDone,
    /// `CopyFail` (`'f'`).
    CopyFail(String),
    /// A password / SASL / GSS response (`'p'`); opaque and not query-relevant.
    PasswordMessage(Bytes),
    /// Any other tag (e.g. `FunctionCall`), retained verbatim.
    Unknown {
        /// The message tag.
        tag: u8,
        /// The message body (payload after the length field).
        body: Bytes,
    },
}

/// Body of a simple `Query` message.
#[derive(Debug, Clone, PartialEq)]
pub struct Query {
    /// The SQL text.
    pub sql: String,
}

/// Body of a `Parse` message.
#[derive(Debug, Clone, PartialEq)]
pub struct Parse {
    /// The destination prepared-statement name (empty = unnamed).
    pub statement: String,
    /// The SQL text.
    pub query: String,
    /// Explicitly specified parameter type OIDs (may be empty / partial).
    pub param_types: Vec<Oid>,
}

/// Body of a `Bind` message.
#[derive(Debug, Clone, PartialEq)]
pub struct Bind {
    /// The destination portal name (empty = unnamed).
    pub portal: String,
    /// The source prepared-statement name (empty = unnamed).
    pub statement: String,
    /// Per-parameter format codes (0 = text, 1 = binary). If it has length 1
    /// the single code applies to all parameters; if empty all are text.
    pub param_formats: Vec<i16>,
    /// Parameter values (`None` = `NULL`).
    pub params: Vec<Option<Bytes>>,
    /// Result-column format codes.
    pub result_formats: Vec<i16>,
}

impl Bind {
    /// The wire format code for parameter `idx`, applying the PostgreSQL rules
    /// for the abbreviated forms (empty = all text, single = uniform).
    pub fn format_for(&self, idx: usize) -> i16 {
        match self.param_formats.len() {
            0 => crate::value::FORMAT_TEXT,
            1 => self.param_formats[0],
            _ => self
                .param_formats
                .get(idx)
                .copied()
                .unwrap_or(crate::value::FORMAT_TEXT),
        }
    }
}

/// Body of a `Describe` message.
#[derive(Debug, Clone, PartialEq)]
pub struct Describe {
    /// Whether a statement or portal is being described.
    pub target: Target,
    /// The statement/portal name (empty = unnamed).
    pub name: String,
}

/// Body of an `Execute` message.
#[derive(Debug, Clone, PartialEq)]
pub struct Execute {
    /// The portal to execute (empty = unnamed).
    pub portal: String,
    /// Maximum rows to return; `0` means "no limit".
    pub max_rows: i32,
}

/// Body of a `Close` message.
#[derive(Debug, Clone, PartialEq)]
pub struct Close {
    /// Whether a statement or portal is being closed.
    pub target: Target,
    /// The statement/portal name (empty = unnamed).
    pub name: String,
}

impl Message {
    /// Parse a single frontend message from `buf`, advancing it past the
    /// consumed bytes.
    ///
    /// Returns `Ok(None)` when `buf` does not yet contain a complete message
    /// (more bytes are needed); the buffer is left untouched in that case.
    pub fn parse(buf: &mut BytesMut) -> Result<Option<Message>, ParseError> {
        if buf.len() < 5 {
            return Ok(None);
        }

        let tag = buf[0];
        let len = i32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
        if len < 4 {
            return Err(ParseError::InvalidLength { tag, len });
        }

        // Total bytes on the wire = 1 (tag) + len (which includes its own 4 bytes).
        let total = len as usize + 1;
        if buf.len() < total {
            return Ok(None);
        }

        let frame = buf.split_to(total).freeze();
        // Payload begins after the tag (1) and length (4).
        let mut cur = Cursor::new(frame.slice(5..));

        let msg = match tag {
            TAG_QUERY => Message::Query(Query { sql: cur.cstr()? }),
            TAG_PARSE => {
                let statement = cur.cstr()?;
                let query = cur.cstr()?;
                let n = cur.i16()? as usize;
                let mut param_types = Vec::with_capacity(n);
                for _ in 0..n {
                    param_types.push(cur.u32()?);
                }
                Message::Parse(Parse {
                    statement,
                    query,
                    param_types,
                })
            }
            TAG_BIND => {
                let portal = cur.cstr()?;
                let statement = cur.cstr()?;
                let nf = cur.i16()? as usize;
                let mut param_formats = Vec::with_capacity(nf);
                for _ in 0..nf {
                    param_formats.push(cur.i16()?);
                }
                let nv = cur.i16()? as usize;
                let mut params = Vec::with_capacity(nv);
                for _ in 0..nv {
                    let vlen = cur.i32()?;
                    if vlen < 0 {
                        params.push(None);
                    } else {
                        params.push(Some(cur.take(vlen as usize)?));
                    }
                }
                let nr = cur.i16()? as usize;
                let mut result_formats = Vec::with_capacity(nr);
                for _ in 0..nr {
                    result_formats.push(cur.i16()?);
                }
                Message::Bind(Bind {
                    portal,
                    statement,
                    param_formats,
                    params,
                    result_formats,
                })
            }
            TAG_DESCRIBE => {
                let target = Target::from_byte(cur.u8()?);
                let name = cur.cstr()?;
                Message::Describe(Describe { target, name })
            }
            TAG_EXECUTE => {
                let portal = cur.cstr()?;
                let max_rows = cur.i32()?;
                Message::Execute(Execute { portal, max_rows })
            }
            TAG_CLOSE => {
                let target = Target::from_byte(cur.u8()?);
                let name = cur.cstr()?;
                Message::Close(Close { target, name })
            }
            TAG_SYNC => Message::Sync,
            TAG_FLUSH => Message::Flush,
            TAG_TERMINATE => Message::Terminate,
            TAG_COPY_DATA => Message::CopyData(cur.rest()),
            TAG_COPY_DONE => Message::CopyDone,
            TAG_COPY_FAIL => Message::CopyFail(cur.cstr()?),
            TAG_PASSWORD => Message::PasswordMessage(cur.rest()),
            other => Message::Unknown {
                tag: other,
                body: cur.rest(),
            },
        };

        Ok(Some(msg))
    }
}

/// A minimal big-endian reader over a `Bytes` message body.
struct Cursor {
    bytes: Bytes,
}

impl Cursor {
    fn new(bytes: Bytes) -> Cursor {
        Cursor { bytes }
    }

    fn ensure(&self, n: usize) -> Result<(), ParseError> {
        if self.bytes.remaining() < n {
            Err(ParseError::UnexpectedEof)
        } else {
            Ok(())
        }
    }

    fn u8(&mut self) -> Result<u8, ParseError> {
        self.ensure(1)?;
        Ok(self.bytes.get_u8())
    }

    fn i16(&mut self) -> Result<i16, ParseError> {
        self.ensure(2)?;
        Ok(self.bytes.get_i16())
    }

    fn i32(&mut self) -> Result<i32, ParseError> {
        self.ensure(4)?;
        Ok(self.bytes.get_i32())
    }

    fn u32(&mut self) -> Result<u32, ParseError> {
        self.ensure(4)?;
        Ok(self.bytes.get_u32())
    }

    /// Read a NUL-terminated string, decoded lossily as UTF-8 so odd encodings
    /// never break the tracer.
    fn cstr(&mut self) -> Result<String, ParseError> {
        let nul = self
            .bytes
            .iter()
            .position(|&b| b == 0)
            .ok_or(ParseError::UnexpectedEof)?;
        let s = String::from_utf8_lossy(&self.bytes[..nul]).into_owned();
        self.bytes.advance(nul + 1);
        Ok(s)
    }

    /// Take exactly `n` bytes as an owned (zero-copy) slice.
    fn take(&mut self, n: usize) -> Result<Bytes, ParseError> {
        self.ensure(n)?;
        Ok(self.bytes.split_to(n))
    }

    /// Consume the remaining bytes.
    fn rest(&mut self) -> Bytes {
        self.bytes.split_off(0)
    }
}
