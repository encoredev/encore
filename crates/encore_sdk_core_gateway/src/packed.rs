//! The packed buffers hook events and decisions cross the C ABI in: a batch
//! of events for the binding ([`encode_batch`]), and its answer to a
//! `request` or `response` event ([`decode_request_reply`],
//! [`decode_response_reply`]).
//!
//! Binary rather than JSON: a request crosses twice, its view and its
//! answer, and a body chunk is bytes, which JSON would have to escape or
//! base64. Each field is read in order, so neither side needs offsets.
//!
//! All integers are little-endian.
//!
//! ```text
//! str    u32 length, then that many bytes of UTF-8
//! bytes  u32 length, then that many bytes
//! pairs  u32 count, then count × (str name, str value)
//! hooks  u8: 1 request, 2 request body, 4 response, 8 response body, 16 complete
//!
//! batch
//!   0 u8   version (1)
//!   1 [3]  reserved
//!   4 u32  event count
//!   8 u64  batch sequence: 0, 1, 2, … in the order batches were taken, so
//!          a binding pulling with several threads hands events on in the
//!          order they were queued
//!  16      events
//!
//! event
//!   0 u8   kind: 1 request, 2 request body, 3 response, 4 response body,
//!               5 complete, 6 finish
//!   1 u8   flags: 1 a reply is awaited; 2 the body's last chunk
//!   2 [2]  reserved
//!   4 u32  middleware id, as registered
//!   8 u64  request id
//!  16 u64  event id: what a reply answers; 0 when none is awaited
//!  24 u32  payload length
//!  28      payload:
//!          request: view
//!          request body, response body: the chunk's bytes, the whole payload
//!          response: u16 status, pairs headers (the declared reads)
//!          complete: view, u16 status (0: none was written), u8 flags
//!                    (1 rejected by, 2 error, 4 upstream duration), str
//!                    rejected by, str error, i64 received (unix nanos),
//!                    u64 duration (nanos), u64 upstream duration (nanos),
//!                    u64 request body size, u64 response body size
//!          finish: empty; the last event of the request for the middleware
//!
//! view
//!   str gateway, str service, str route, str method, str path,
//!   str host (empty: none), str client ip (empty: none),
//!   pairs path parameters, pairs headers, pairs query, pairs cookies,
//!   str traceparent (empty: none), str tracestate (empty: none),
//!   pairs Request Context (name, encoded value), hooks still to be called
//!
//! reply to a request event
//!   u8 kind: 0 continue, 1 respond, 2 fail
//!   continue: u32 edit count, edits; u32 field count, fields;
//!             u32 attribute count, attributes; hooks skipped
//!   respond:  u16 status, str error code (empty: none, and the body is
//!             sent), str message, pairs headers, u8 has body, bytes body
//!   fail:     u8 how (0 error, 1 panic, 2 timed out where the binding
//!             runs it), str message
//! reply to a response event
//!   u8 kind: 0 edits, 2 fail
//!   edits: u32 edit count, edits
//!   fail:  as above
//!
//! edit       u8 op (0 set, 1 add, 2 remove), str name, str value (empty
//!            for remove)
//! field      str name, u8 (1 set, 0 unset), str encoded value (empty when
//!            unset)
//! attribute  str key, u8 type (0 string, 1 bool, 2 int, 3 float), value:
//!            str | u8 | i64 | f64
//! ```

use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use encore_gateway::middleware::{
    AttributeValue, Completed, Continue, Decision, HeaderEdit, Hooks, Rejection, RequestView,
};

pub const VERSION: u8 = 1;

pub const KIND_REQUEST: u8 = 1;
pub const KIND_REQUEST_BODY: u8 = 2;
pub const KIND_RESPONSE: u8 = 3;
pub const KIND_RESPONSE_BODY: u8 = 4;
pub const KIND_COMPLETE: u8 = 5;
pub const KIND_FINISH: u8 = 6;

pub const FLAG_REPLY: u8 = 1;
pub const FLAG_END: u8 = 2;

const COMPLETE_REJECTED_BY: u8 = 1;
const COMPLETE_ERROR: u8 = 2;
const COMPLETE_UPSTREAM: u8 = 4;

const REPLY_CONTINUE: u8 = 0;
const REPLY_RESPOND: u8 = 1;
const REPLY_FAIL: u8 = 2;

const FAIL_PANIC: u8 = 1;
const FAIL_TIMEOUT: u8 = 2;

/// A hook event, queued for the binding.
#[derive(Debug, Clone)]
pub struct Event {
    pub middleware: u32,
    pub request: u64,
    /// What a reply answers; 0 when none is awaited.
    pub event_id: u64,
    pub payload: Payload,
}

#[derive(Debug, Clone)]
pub enum Payload {
    Request(Box<RequestView>),
    RequestBody {
        chunk: Bytes,
        end: bool,
    },
    Response {
        status: u16,
        headers: Vec<(String, String)>,
    },
    ResponseBody {
        chunk: Bytes,
        end: bool,
    },
    Complete(Box<Completed>),
    Finish,
}

impl Event {
    fn kind(&self) -> u8 {
        match self.payload {
            Payload::Request(_) => KIND_REQUEST,
            Payload::RequestBody { .. } => KIND_REQUEST_BODY,
            Payload::Response { .. } => KIND_RESPONSE,
            Payload::ResponseBody { .. } => KIND_RESPONSE_BODY,
            Payload::Complete(_) => KIND_COMPLETE,
            Payload::Finish => KIND_FINISH,
        }
    }

    fn flags(&self) -> u8 {
        let mut flags = 0;
        if self.event_id != 0 {
            flags |= FLAG_REPLY;
        }
        if let Payload::RequestBody { end: true, .. } | Payload::ResponseBody { end: true, .. } =
            self.payload
        {
            flags |= FLAG_END;
        }
        flags
    }
}

/// `events` as a batch, the `sequence`th taken.
pub fn encode_batch(sequence: u64, events: &[Event]) -> Vec<u8> {
    let mut w = Writer(Vec::with_capacity(16 + events.len() * 256));
    w.u8(VERSION);
    w.0.extend_from_slice(&[0; 3]);
    w.u32(events.len() as u32);
    w.u64(sequence);
    for event in events {
        w.u8(event.kind());
        w.u8(event.flags());
        w.0.extend_from_slice(&[0; 2]);
        w.u32(event.middleware);
        w.u64(event.request);
        w.u64(event.event_id);
        let length_at = w.0.len();
        w.u32(0);
        match &event.payload {
            Payload::Request(view) => w.view(view),
            Payload::RequestBody { chunk, .. } | Payload::ResponseBody { chunk, .. } => {
                w.0.extend_from_slice(chunk)
            }
            Payload::Response { status, headers } => {
                w.u16(*status);
                w.pairs(headers);
            }
            Payload::Complete(done) => w.completed(done),
            Payload::Finish => {}
        }
        let length = (w.0.len() - length_at - 4) as u32;
        w.0[length_at..length_at + 4].copy_from_slice(&length.to_le_bytes());
    }
    w.0
}

/// A binding's answer to a `request` event: the decision, or the hook's
/// failure. `Err` is a buffer that does not decode.
pub fn decode_request_reply(buf: &[u8]) -> Result<Reply<Decision>, String> {
    let mut r = Reader(buf);
    let reply = match r.u8()? {
        REPLY_CONTINUE => {
            let header_edits = r.edits()?;
            let mut context = Vec::new();
            for _ in 0..r.u32()? {
                let name = r.str()?;
                let set = r.u8()? != 0;
                let value = r.str()?;
                context.push((name, set.then_some(value)));
            }
            let mut attributes = Vec::new();
            for _ in 0..r.u32()? {
                let key = r.str()?;
                let value = match r.u8()? {
                    0 => AttributeValue::String(r.str()?),
                    1 => AttributeValue::Bool(r.u8()? != 0),
                    2 => AttributeValue::Int(r.i64()?),
                    3 => AttributeValue::Float(f64::from_bits(r.u64()?)),
                    other => return Err(format!("unknown attribute type {other}")),
                };
                attributes.push((key, value));
            }
            let skip = hooks(r.u8()?);
            Reply::Ok(Decision::Continue(Continue {
                header_edits,
                context,
                attributes,
                skip,
            }))
        }
        REPLY_RESPOND => {
            let status = r.u16()?;
            let code = r.str()?;
            let message = r.str()?;
            let headers = r.pairs()?;
            let has_body = r.u8()? != 0;
            let body = r.bytes()?;
            Reply::Ok(Decision::Respond(Rejection {
                status,
                code: (!code.is_empty()).then_some(code),
                message,
                headers,
                body: has_body.then(|| Bytes::copy_from_slice(body)),
            }))
        }
        REPLY_FAIL => r.failure()?,
        other => return Err(format!("unknown reply kind {other}")),
    };
    r.end()?;
    Ok(reply)
}

/// A binding's answer to a `response` event: its edits to the response's
/// headers, or the hook's failure.
pub fn decode_response_reply(buf: &[u8]) -> Result<Reply<Vec<HeaderEdit>>, String> {
    let mut r = Reader(buf);
    let reply = match r.u8()? {
        REPLY_CONTINUE => Reply::Ok(r.edits()?),
        REPLY_FAIL => r.failure()?,
        other => return Err(format!("unknown reply kind {other}")),
    };
    r.end()?;
    Ok(reply)
}

/// What a hook answered.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply<T> {
    Ok(T),
    /// It returned an error.
    Error(String),
    /// It panicked, or threw.
    Panic(String),
    /// It ran out of time where the binding runs it, which times it by the
    /// Middleware's deadline too: a timeout, as the gateway's own is.
    Timeout(String),
}

/// The hook set of the bits in `bits`, as [`Hooks`] numbers them.
fn hooks(bits: u8) -> Hooks {
    [
        Hooks::REQUEST,
        Hooks::REQUEST_BODY,
        Hooks::RESPONSE,
        Hooks::RESPONSE_BODY,
        Hooks::COMPLETE,
    ]
    .into_iter()
    .enumerate()
    .filter(|(bit, _)| bits & (1 << bit) != 0)
    .fold(Hooks::NONE, |set, (_, hook)| set | hook)
}

/// The bits of `set`.
fn hook_bits(set: Hooks) -> u8 {
    [
        Hooks::REQUEST,
        Hooks::REQUEST_BODY,
        Hooks::RESPONSE,
        Hooks::RESPONSE_BODY,
        Hooks::COMPLETE,
    ]
    .into_iter()
    .enumerate()
    .filter(|(_, hook)| set.contains(*hook))
    .fold(0, |bits, (bit, _)| bits | (1 << bit))
}

struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes());
    }
    fn pairs(&mut self, pairs: &[(String, String)]) {
        self.u32(pairs.len() as u32);
        for (name, value) in pairs {
            self.str(name);
            self.str(value);
        }
    }

    fn view(&mut self, view: &RequestView) {
        self.str(&view.gateway);
        self.str(&view.service);
        self.str(&view.route);
        self.str(&view.method);
        self.str(&view.path);
        self.str(view.host.as_deref().unwrap_or_default());
        self.str(&view.client_ip.map(|ip| ip.to_string()).unwrap_or_default());
        self.pairs(&view.params);
        self.pairs(&view.headers);
        self.pairs(&view.query);
        self.pairs(&view.cookies);
        let trace = view.trace.as_ref();
        self.str(trace.map_or("", |t| &t.traceparent));
        self.str(
            trace
                .and_then(|t| t.tracestate.as_deref())
                .unwrap_or_default(),
        );
        self.pairs(&view.context);
        self.u8(hook_bits(view.hooks));
    }

    fn completed(&mut self, done: &Completed) {
        self.view(&done.request);
        self.u16(done.status);
        let mut flags = 0;
        if done.rejected_by.is_some() {
            flags |= COMPLETE_REJECTED_BY;
        }
        if done.error.is_some() {
            flags |= COMPLETE_ERROR;
        }
        if done.upstream_duration.is_some() {
            flags |= COMPLETE_UPSTREAM;
        }
        self.u8(flags);
        self.str(done.rejected_by.as_deref().unwrap_or_default());
        self.str(done.error.as_deref().unwrap_or_default());
        let received = match done.received.duration_since(UNIX_EPOCH) {
            Ok(since) => since.as_nanos() as i64,
            Err(before) => -(before.duration().as_nanos() as i64),
        };
        self.u64(received as u64);
        self.u64(nanos(done.duration));
        self.u64(done.upstream_duration.map_or(0, nanos));
        self.u64(done.request_body_size);
        self.u64(done.response_body_size);
    }
}

fn nanos(d: Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        if self.0.len() < n {
            return Err("truncated".to_string());
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> Result<i64, String> {
        Ok(self.u64()? as i64)
    }
    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let n = self.u32()? as usize;
        self.take(n)
    }
    fn str(&mut self) -> Result<String, String> {
        let bytes = self.bytes()?;
        std::str::from_utf8(bytes)
            .map(str::to_string)
            .map_err(|_| "a string is not UTF-8".to_string())
    }
    fn pairs(&mut self) -> Result<Vec<(String, String)>, String> {
        let n = self.u32()?;
        let mut pairs = Vec::with_capacity(n.min(64) as usize);
        for _ in 0..n {
            pairs.push((self.str()?, self.str()?));
        }
        Ok(pairs)
    }
    fn edits(&mut self) -> Result<Vec<HeaderEdit>, String> {
        let n = self.u32()?;
        let mut edits = Vec::with_capacity(n.min(64) as usize);
        for _ in 0..n {
            let op = self.u8()?;
            let name = self.str()?;
            let value = self.str()?;
            edits.push(match op {
                0 => HeaderEdit::Set { name, value },
                1 => HeaderEdit::Add { name, value },
                2 => HeaderEdit::Remove { name },
                other => return Err(format!("unknown header edit {other}")),
            });
        }
        Ok(edits)
    }
    fn failure<T>(&mut self) -> Result<Reply<T>, String> {
        let how = self.u8()?;
        let message = self.str()?;
        Ok(match how {
            FAIL_PANIC => Reply::Panic(message),
            FAIL_TIMEOUT => Reply::Timeout(message),
            _ => Reply::Error(message),
        })
    }
    fn end(&self) -> Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(format!("{} bytes after the reply", self.0.len()))
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
