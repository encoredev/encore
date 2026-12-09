//! The bodies an edge span records, and why one is withheld.
//!
//! A body is recorded when the request matched a known endpoint whose
//! recording is a redaction, by the rules its route lists for it
//! as sent, up to the configured limit, when
//! they are empty, its frames counted and trailers redacted as headers.
//! Otherwise a [`Recorder`] reads it as it passes, a chunk at a
//! time, deciding as early as its bytes allow; the bytes sent on are never
//! held or touched. A response's recorder starts with its headers, before
//! its body.
//!
//! Its content decides how it is read, not its content type; its headers
//! only say how it is encoded, or that it is server-sent events. A body
//! `content-encoding` names gzip (`gzip`, `x-gzip`) or `deflate` is
//! inflated as it comes, and a compressed frame, `grpc-encoding` naming
//! one, once whole: the recorded copy is the inflated one, a frame with its
//! compressed flag cleared and its length rewritten. The size limit is on
//! the inflated bytes, inflating stopping there. It is withheld, its payload
//! event carrying [`Withheld`] and no content, when it is:
//!
//! - a stream, whatever its rules: more than one message frame, or a
//!   `text/event-stream` content type, which the service sending it gives;
//! - compressed: encoded otherwise (`br`, `zstd`, several encodings), the
//!   body whatever its rules, its frames where it has rules; or a frame's
//!   compressed flag set without `grpc-encoding` naming gzip or `deflate`;
//! - larger than the size limit;
//! - malformed: data that does not inflate, frames that do not tile it, a
//!   flag no protocol defines, trailers that are not header lines, an
//!   end-of-stream frame that is not JSON, or a message its rules' paths
//!   cannot be followed through;
//! - unrecognized: a message none of the formats its rules list reads.
//!
//! A body whose first byte is a frame flag is gRPC, gRPC-Web or Connect
//! frames: a flags byte, a 4-byte big-endian length, and that many bytes.
//! One whose first characters are base64 of a frame flag is gRPC-Web text,
//! base64 over frames, padded chunks one after another. Any other is one
//! message. Each message is redacted as its bytes pass, a compressed one as
//! it inflates, straight into the recorded copy ([`encore_runtimecfg::redact`]), its
//! frame's length written once it ends, and the copy of gRPC-Web text
//! encoded in base64 again in place: one buffer a body, and none of its
//! input held but a frame's header and what [`Message`] keeps to read a
//! message again. Trailers follow the exchange's header redaction policy;
//! Connect's end-of-stream frame is kept as sent.

use std::io::Write as _;
use std::sync::Arc;

use http::{HeaderMap, header};

use super::values::{REDACTED, REDACTED_HEADERS, redact_cookies};
use encore_runtimecfg::redact::{Message, Rules, Unreadable};

/// Why a payload event carries no content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Withheld {
    Compressed,
    Malformed,
    Unrecognized,
    TooLarge,
    Streaming,
}

impl Withheld {
    pub fn as_str(self) -> &'static str {
        match self {
            Withheld::Compressed => "compressed",
            Withheld::Malformed => "malformed",
            Withheld::Unrecognized => "unrecognized",
            Withheld::TooLarge => "too_large",
            Withheld::Streaming => "streaming",
        }
    }
}

impl From<Unreadable> for Withheld {
    fn from(why: Unreadable) -> Self {
        match why {
            Unreadable::Unrecognized => Withheld::Unrecognized,
            Unreadable::Malformed => Withheld::Malformed,
        }
    }
}

/// What a body is recorded as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    /// Nothing: no payload event.
    Nothing,
    /// Its recorded copy, and whether the body had more.
    Content { body: Vec<u8>, truncated: bool },
    /// Why its payload event carries no content.
    Withheld(Withheld),
}

/// Records one body by its route's rules, fed its chunks as they pass,
/// inflating them first when the body is gzip or deflate.
///
/// It holds the recorded copy, no larger than the size limit but for what
/// redaction adds, an inflater's window, and what [`Message`] keeps;
/// nothing once the body's outcome is known.
#[derive(Debug, Default)]
pub struct Recorder {
    /// None: nothing is recorded.
    rules: Option<Arc<Rules>>,
    max_size: usize,
    /// How its headers say the body is encoded (`content-encoding`), and its
    /// frames (`grpc-encoding`).
    body: Codec,
    frames: Codec,
    /// Whether they say it is a stream of server-sent events.
    event_stream: bool,
    trailers: Arc<TrailerPolicy>,
    input: Input,
}

/// How a body's bytes reach the pipeline that reads them.
#[derive(Debug, Default)]
enum Input {
    /// Nothing is recorded.
    #[default]
    Off,
    /// Its outcome was known from its headers.
    Withheld(Withheld),
    Plain(Pipeline),
    Gzip(Box<flate2::write::GzDecoder<Pipeline>>),
    Deflate(Box<flate2::write::ZlibDecoder<Pipeline>>),
    /// Inflating stopped: the pipeline's outcome is known.
    Inflated(Pipeline),
}

/// How a body or a frame is encoded.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Codec {
    #[default]
    Identity,
    Gzip,
    Deflate,
    /// An encoding not decoded: withheld as `compressed`.
    Other,
}

/// The encoding the header `name` of `headers` names: one of `gzip`,
/// `x-gzip`, `deflate` or `identity`, alone, or another.
fn codec(headers: &HeaderMap, name: &str) -> Codec {
    let mut values = headers.get_all(name).iter();
    let (Some(value), None) = (values.next(), values.next()) else {
        return match headers.contains_key(name) {
            true => Codec::Other,
            false => Codec::Identity,
        };
    };
    match value
        .to_str()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Ok("" | "identity") => Codec::Identity,
        Ok("gzip" | "x-gzip") => Codec::Gzip,
        Ok("deflate") => Codec::Deflate,
        _ => Codec::Other,
    }
}

impl Recorder {
    /// A recorder of a body with `headers` by `rules`, recording nothing
    /// without any.
    #[doc(hidden)]
    pub fn new(rules: Option<Arc<Rules>>, headers: &HeaderMap, max_size: usize) -> Self {
        Self::with_trailers(rules, headers, max_size, Arc::default())
    }

    pub fn with_trailers(
        rules: Option<Arc<Rules>>,
        headers: &HeaderMap,
        max_size: usize,
        trailers: Arc<TrailerPolicy>,
    ) -> Self {
        let mut recorder = Recorder {
            rules,
            max_size,
            body: codec(headers, "content-encoding"),
            frames: codec(headers, "grpc-encoding"),
            event_stream: is_event_stream(headers),
            input: Input::Off,
            trailers,
        };
        recorder.restart();
        recorder
    }

    /// Drops what was recorded, to record the body again from its start.
    pub fn restart(&mut self) {
        let Some(rules) = self.rules.clone() else {
            self.input = Input::Off;
            return;
        };
        if rules.omit {
            self.input = Input::Withheld(Withheld::Unrecognized);
            return;
        }
        if self.event_stream {
            self.input = Input::Withheld(Withheld::Streaming);
            return;
        }
        if self.body == Codec::Other || (!rules.is_empty() && self.frames == Codec::Other) {
            self.input = Input::Withheld(Withheld::Compressed);
            return;
        }
        let pipeline = Pipeline {
            state: match rules.is_empty() {
                true => State::Copy(Vec::new(), false, Count::default()),
                false => State::Sniff(Vec::new()),
            },
            rules,
            max_size: self.max_size,
            frames: self.frames,
            seen: 0,
            trailers: self.trailers.clone(),
        };
        self.input = match self.body {
            Codec::Gzip => Input::Gzip(Box::new(flate2::write::GzDecoder::new(pipeline))),
            Codec::Deflate => Input::Deflate(Box::new(flate2::write::ZlibDecoder::new(pipeline))),
            Codec::Identity | Codec::Other => Input::Plain(pipeline),
        };
    }

    /// Records `chunk`, the body's next bytes.
    pub fn push(&mut self, chunk: &[u8]) {
        let written = match &mut self.input {
            Input::Plain(pipeline) => {
                pipeline.push(chunk);
                return;
            }
            Input::Gzip(d) => d.write_all(chunk).map_err(|_| std::mem::take(d.get_mut())),
            Input::Deflate(d) => d.write_all(chunk).map_err(|_| std::mem::take(d.get_mut())),
            Input::Off | Input::Withheld(_) | Input::Inflated(_) => return,
        };
        if let Err(pipeline) = written {
            self.input = Input::Inflated(inflated(pipeline));
        }
    }

    /// The body as recorded, once it ended: a message is redacted, frames
    /// end where the body does, and so does an encoded body.
    pub fn finish(self) -> Recorded {
        let pipeline = match self.input {
            Input::Off => return Recorded::Nothing,
            Input::Withheld(why) => return Recorded::Withheld(why),
            Input::Plain(pipeline) | Input::Inflated(pipeline) => pipeline,
            Input::Gzip(mut d) => match d.try_finish() {
                Ok(()) => std::mem::take(d.get_mut()),
                Err(_) => inflated(std::mem::take(d.get_mut())),
            },
            Input::Deflate(mut d) => match d.try_finish() {
                Ok(()) => std::mem::take(d.get_mut()),
                Err(_) => inflated(std::mem::take(d.get_mut())),
            },
        };
        pipeline.finish()
    }

    /// The bytes it holds: raw ones not yet redacted, and the recorded
    /// copy.
    #[doc(hidden)]
    pub fn held(&self) -> usize {
        match &self.input {
            Input::Off | Input::Withheld(_) => 0,
            Input::Plain(p) | Input::Inflated(p) => p.held(),
            Input::Gzip(d) => d.get_ref().held(),
            Input::Deflate(d) => d.get_ref().held(),
        }
    }
}

/// `pipeline`, whose inflater stopped: on its outcome, or, without one, on
/// data that does not inflate, a malformed body.
fn inflated(mut pipeline: Pipeline) -> Pipeline {
    if !pipeline.done() {
        pipeline.state = State::Withheld(Withheld::Malformed);
    }
    pipeline
}

/// Reads a body's bytes, after any inflating, by its route's rules.
#[derive(Debug, Default)]
struct Pipeline {
    rules: Arc<Rules>,
    max_size: usize,
    /// How its frames are encoded.
    frames: Codec,
    /// The body's bytes so far.
    seen: usize,
    trailers: Arc<TrailerPolicy>,
    state: State,
}

#[derive(Debug, Default)]
enum State {
    /// Nothing is recorded.
    #[default]
    Off,
    /// Recorded as sent, up to the size limit: its bytes, whether it had
    /// more, and its frames, counted, if it is framed.
    Copy(Vec<u8>, bool, Count),
    /// Its outcome is known: withheld.
    Withheld(Withheld),
    /// Its first bytes, too few yet to tell how to read it.
    Sniff(Vec<u8>),
    /// One message, and its recorded copy so far.
    Message(Message, Vec<u8>),
    Frames(Frames),
    Base64(Base64),
}

impl Pipeline {
    /// Records `chunk`, the body's next bytes.
    fn push(&mut self, chunk: &[u8]) {
        self.seen = self.seen.saturating_add(chunk.len());
        let max_size = self.max_size;
        match &mut self.state {
            State::Off | State::Withheld(_) => return,
            State::Copy(body, truncated, count) => {
                let take = max_size.saturating_sub(body.len()).min(chunk.len());
                grow(body, take, 0, max_size);
                body.extend_from_slice(&chunk[..take]);
                *truncated |= take < chunk.len();
                if !count.push(chunk) {
                    return;
                }
                self.state = State::Withheld(Withheld::Streaming);
                return;
            }
            _ => {}
        }
        let outcome = if self.seen > max_size {
            Err(Withheld::TooLarge)
        } else {
            read(
                &mut self.state,
                chunk,
                &self.rules,
                max_size,
                self.frames,
                &self.trailers,
            )
        };
        if let Err(why) = outcome {
            self.state = State::Withheld(why);
        }
    }

    /// Whether more bytes change nothing: its outcome is known, or, recorded
    /// as sent, it is cut at the size limit.
    fn done(&self) -> bool {
        matches!(
            self.state,
            State::Off | State::Withheld(_) | State::Copy(_, true, _)
        )
    }

    fn finish(self) -> Recorded {
        let outcome = match self.state {
            State::Off => return Recorded::Nothing,
            State::Copy(body, truncated, count) => {
                return match copy_trailers(body, truncated, count, &self.trailers) {
                    Ok(body) => Recorded::Content { body, truncated },
                    Err(why) => Recorded::Withheld(why),
                };
            }
            State::Withheld(why) => Err(why),
            State::Sniff(head) if head.is_empty() => Ok(Vec::new()),
            State::Sniff(head) => {
                let mut out = Vec::new();
                let mut message = Message::new(0);
                message
                    .push(&self.rules, &head, &mut out)
                    .and_then(|()| message.finish(&self.rules, &mut out))
                    .map(|()| out)
                    .map_err(Withheld::from)
            }
            State::Message(message, mut out) => message
                .finish(&self.rules, &mut out)
                .map(|()| out)
                .map_err(Withheld::from),
            State::Frames(frames) => frames.finish(),
            State::Base64(base64) => base64.finish(),
        };
        match outcome {
            Ok(body) => Recorded::Content {
                body,
                truncated: false,
            },
            Err(why) => Recorded::Withheld(why),
        }
    }

    fn held(&self) -> usize {
        match &self.state {
            State::Off | State::Withheld(_) => 0,
            State::Copy(body, ..) | State::Sniff(body) | State::Message(_, body) => body.capacity(),
            State::Frames(frames) => frames.held(),
            State::Base64(base64) => base64.frames.held(),
        }
    }
}

/// An inflater's output: the bytes go on through the pipeline, which stops
/// the inflating, by failing the write, once its outcome is known or, as
/// sent, it is cut at the size limit.
impl std::io::Write for Pipeline {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.done() {
            return Err(std::io::Error::other("recorded"));
        }
        self.push(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Reads `chunk` into `state`, a body's way of being read so far, of a body
/// no larger than `max_size`, its frames encoded as `frames` says.
fn read(
    state: &mut State,
    chunk: &[u8],
    rules: &Arc<Rules>,
    max_size: usize,
    frames: Codec,
    trailers: &TrailerPolicy,
) -> Result<(), Withheld> {
    match state {
        State::Sniff(head) => {
            // Two bytes tell.
            let (told, rest) = chunk.split_at((2 - head.len()).min(chunk.len()));
            head.extend_from_slice(told);
            let Some(mode) = sniff(head) else {
                return Ok(());
            };
            let head = std::mem::take(head);
            *state = mode;
            read(state, &head, rules, max_size, frames, trailers)?;
            read(state, rest, rules, max_size, frames, trailers)
        }
        State::Message(message, out) => {
            grow(out, chunk.len(), REDACTION, max_size);
            message.push(rules, chunk, out).map_err(Withheld::from)
        }
        State::Frames(f) => f.push(chunk, rules, max_size, frames, trailers),
        State::Base64(base64) => base64.push(chunk, rules, max_size, frames, trailers),
        State::Off | State::Copy(..) | State::Withheld(_) => Ok(()),
    }
}

/// Makes room in `buf` for `more` bytes, and `slack` more, where doubling
/// as it fills would take it past `max_size`, the most a body holds: to
/// `max_size`, or, past it, by [`SLACK`] more, what redaction adds to a
/// recorded copy no larger. Below, it doubles as it fills, as big as what
/// is written to it, not what is read.
fn grow(buf: &mut Vec<u8>, more: usize, slack: usize, max_size: usize) {
    let need = buf.len() + more + slack;
    if buf.capacity() >= need {
        return;
    }
    let want = match need > max_size {
        true => need + SLACK,
        false if buf.capacity() * 2 > max_size => max_size,
        false => return,
    };
    buf.reserve_exact(want - buf.len());
}

/// How much more than it needs a recorded copy past the size limit grows
/// by, so redaction's few bytes more do not move it each time.
const SLACK: usize = 1 << 10;

/// The room a message's reader is given beyond the bytes it reads: a
/// redaction's `[REDACTED]` is longer than many a value it replaces.
const REDACTION: usize = 64;

/// Whether `payload` is one JSON document.
fn is_json(payload: &[u8]) -> bool {
    serde_json::from_slice::<serde::de::IgnoredAny>(payload).is_ok()
}

/// Whether `headers` say the body is server-sent events: a
/// `text/event-stream` content type, which the service sending it gives.
fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"))
}

/// Counts binary or base64 frames without retaining their payloads.
#[derive(Debug, Default)]
struct Count {
    head: [u8; 2],
    read: usize,
    mode: Counting,
}

#[derive(Debug, Default)]
enum Counting {
    #[default]
    Sniff,
    Binary(BinaryCount),
    Text {
        count: BinaryCount,
        quantum: [u8; 4],
        read: usize,
    },
    Unframed,
    Malformed,
}

impl Count {
    fn push(&mut self, mut chunk: &[u8]) -> bool {
        while !chunk.is_empty() {
            match &mut self.mode {
                Counting::Sniff => {
                    self.head[self.read] = chunk[0];
                    self.read += 1;
                    chunk = &chunk[1..];
                    if self.read == 1 && is_flag(self.head[0]) {
                        let mut count = BinaryCount::default();
                        count.push(&self.head[..1]);
                        self.mode = Counting::Binary(count);
                    } else if self.read == 1 && sextet(self.head[0]).is_none() {
                        self.mode = Counting::Unframed;
                    } else if self.read == 2 {
                        self.mode = match (sextet(self.head[0]), sextet(self.head[1])) {
                            (Some(high), Some(low)) if is_flag((high << 2) | (low >> 4)) => {
                                Counting::Text {
                                    count: BinaryCount::default(),
                                    quantum: [self.head[0], self.head[1], 0, 0],
                                    read: 2,
                                }
                            }
                            _ => Counting::Unframed,
                        };
                    }
                }
                Counting::Binary(count) => return count.push(chunk),
                Counting::Text {
                    count,
                    quantum,
                    read,
                } => {
                    quantum[*read] = chunk[0];
                    *read += 1;
                    chunk = &chunk[1..];
                    if *read == 4 {
                        *read = 0;
                        let Some((bytes, len)) = decode_quantum(*quantum) else {
                            self.mode = Counting::Malformed;
                            continue;
                        };
                        if count.push(&bytes[..len]) {
                            return true;
                        }
                    }
                }
                Counting::Unframed | Counting::Malformed => return false,
            }
        }
        false
    }

    fn framed(&self, truncated: bool) -> Result<Option<bool>, Withheld> {
        let (count, text, complete) = match &self.mode {
            Counting::Binary(count) => (count, false, true),
            Counting::Text { count, read, .. } => (count, true, *read == 0),
            Counting::Malformed => return Err(Withheld::Malformed),
            _ => return Ok(None),
        };
        if count.malformed || (!truncated && (!complete || count.read != 0 || count.remaining != 0))
        {
            return Err(Withheld::Malformed);
        }
        Ok(Some(text))
    }
}

/// Header recording policy for metadata embedded in framed payloads.
#[derive(Debug, Clone)]
pub struct TrailerPolicy {
    pub credentials: bool,
    pub headers: Vec<String>,
    pub cookies: Vec<String>,
}

impl Default for TrailerPolicy {
    fn default() -> Self {
        Self {
            credentials: true,
            headers: Vec::new(),
            cookies: Vec::new(),
        }
    }
}

impl TrailerPolicy {
    fn redacted(&self, name: &str) -> bool {
        self.headers.iter().any(|n| n == name)
            || (self.credentials
                && (REDACTED_HEADERS.contains(&name) || name.starts_with("x-encore-meta-ctx-")))
    }

    /// Redacts one trailer block in place; returns its new length.
    fn redact(&self, out: &mut Vec<u8>, start: usize, end: usize) -> Result<usize, Withheld> {
        if !is_header_lines(&out[start..end]) {
            return Err(Withheld::Malformed);
        }
        let text = std::str::from_utf8(&out[start..end]).map_err(|_| Withheld::Malformed)?;
        let mut edits = Vec::new();
        let mut offset = start;
        for line in text.split_terminator("\r\n") {
            let (name, raw) = line.split_once(':').ok_or(Withheld::Malformed)?;
            let name =
                http::HeaderName::from_bytes(name.as_bytes()).map_err(|_| Withheld::Malformed)?;
            let value = raw.trim_start_matches([' ', '\t']);
            let begin = offset + line.len() - value.len();
            let replacement = if self.redacted(name.as_str()) {
                Some(REDACTED.to_string())
            } else if name == header::COOKIE || name == header::SET_COOKIE {
                let redacted = redact_cookies(value, &self.cookies, name == header::SET_COOKIE);
                (redacted != value).then_some(redacted)
            } else {
                None
            };
            if let Some(value) = replacement {
                edits.push((begin..offset + line.len(), value));
            }
            offset += line.len() + 2;
        }
        let before = out.len();
        for (range, replacement) in edits.into_iter().rev() {
            out.splice(range, replacement.bytes());
        }
        Ok(out.len() + (end - start) - before)
    }
}

/// Sanitizes trailers in the recorded copy of a body with no body rules.
fn copy_trailers(
    mut body: Vec<u8>,
    truncated: bool,
    count: Count,
    policy: &TrailerPolicy,
) -> Result<Vec<u8>, Withheld> {
    let Some(text) = count.framed(truncated)? else {
        return Ok(body);
    };
    if truncated {
        return Err(Withheld::TooLarge);
    }
    if text {
        let mut write = 0;
        for read in (0..body.len()).step_by(4) {
            let quantum = body[read..read + 4]
                .try_into()
                .map_err(|_| Withheld::Malformed)?;
            let (bytes, len) = decode_quantum(quantum).ok_or(Withheld::Malformed)?;
            body[write..write + len].copy_from_slice(&bytes[..len]);
            write += len;
        }
        body.truncate(write);
    }
    let mut at = 0;
    while at < body.len() {
        let payload = at + 5;
        let len = u32::from_be_bytes(
            body[at + 1..payload]
                .try_into()
                .map_err(|_| Withheld::Malformed)?,
        ) as usize;
        let end = payload + len;
        if end > body.len() {
            return Err(Withheld::Malformed);
        }
        let len = if body[at] == TRAILERS {
            policy.redact(&mut body, payload, end)?
        } else {
            len
        };
        body[at + 1..payload].copy_from_slice(&(len as u32).to_be_bytes());
        at = payload + len;
    }
    if text {
        encode_in_place(&mut body);
    }
    Ok(body)
}

/// Frame boundaries of a body recorded as sent, checked without reading messages.
#[derive(Debug, Default)]
struct BinaryCount {
    header: [u8; 5],
    read: usize,
    remaining: u64,
    messages: u32,
    /// An invalid flag after framing was recognized.
    malformed: bool,
}

impl BinaryCount {
    /// Counts the frames `chunk` begins; whether it is a stream: more than
    /// one message frame.
    fn push(&mut self, mut chunk: &[u8]) -> bool {
        while !chunk.is_empty() && !self.malformed {
            if self.remaining > 0 {
                let skip = self.remaining.min(chunk.len() as u64);
                self.remaining -= skip;
                chunk = &chunk[skip as usize..];
                continue;
            }
            let take = (5 - self.read).min(chunk.len());
            self.header[self.read..self.read + take].copy_from_slice(&chunk[..take]);
            self.read += take;
            chunk = &chunk[take..];
            if self.read < 5 {
                continue;
            }
            self.read = 0;
            match self.header[0] {
                MESSAGE | COMPRESSED => self.messages += 1,
                TRAILERS | END_OF_STREAM => {}
                _ => self.malformed = true,
            }
            if self.messages > 1 {
                return true;
            }
            let [_, a, b, c, d] = self.header;
            self.remaining = u64::from(u32::from_be_bytes([a, b, c, d]));
        }
        false
    }
}

/// How a body beginning with `head` is read, once `head` tells.
fn sniff(head: &[u8]) -> Option<State> {
    let &first = head.first()?;
    if is_flag(first) {
        return Some(State::Frames(Frames::default()));
    }
    let message = || State::Message(Message::new(0), Vec::new());
    let Some(high) = sextet(first) else {
        return Some(message());
    };
    let &second = head.get(1)?;
    match sextet(second) {
        Some(low) if is_flag((high << 2) | (low >> 4)) => Some(State::Base64(Base64::default())),
        _ => Some(message()),
    }
}

/// A message frame's flag.
const MESSAGE: u8 = 0x00;
/// A compressed message frame's flag.
const COMPRESSED: u8 = 0x01;
/// Connect's end-of-stream frame's flag: a JSON document.
const END_OF_STREAM: u8 = 0x02;
/// gRPC-Web's trailers frame's flag: header lines.
const TRAILERS: u8 = 0x80;

/// Whether `flags` is one a frame can carry.
fn is_flag(flags: u8) -> bool {
    matches!(flags, MESSAGE | COMPRESSED | END_OF_STREAM | TRAILERS)
}

/// Frames, read as they come, and their recorded copy: each frame's
/// payload goes straight into it, a message redacted as it does.
#[derive(Debug, Default)]
struct Frames {
    /// The current frame's header, as far as read.
    header: [u8; 5],
    read: usize,
    /// Whether the current frame's header is read and its payload not all.
    in_payload: bool,
    remaining: usize,
    /// Where the current frame begins in `out`.
    start: usize,
    messages: u32,
    /// The current frame's message, and, compressed, its inflater, which
    /// holds the recorded copy while it inflates.
    message: Option<Message>,
    inflating: Option<Box<Inflating>>,
    /// The frames recorded, each message redacted.
    out: Vec<u8>,
}

impl Frames {
    /// Reads `chunk`, its compressed frames encoded as `codec` says.
    fn push(
        &mut self,
        mut chunk: &[u8],
        rules: &Arc<Rules>,
        max_size: usize,
        codec: Codec,
        trailers: &TrailerPolicy,
    ) -> Result<(), Withheld> {
        while !chunk.is_empty() {
            if self.in_payload {
                let take = self.remaining.min(chunk.len());
                self.payload(&chunk[..take], rules, max_size)?;
                self.remaining -= take;
                chunk = &chunk[take..];
                if self.remaining == 0 {
                    self.complete(rules, trailers)?;
                }
                continue;
            }
            let take = (5 - self.read).min(chunk.len());
            self.header[self.read..self.read + take].copy_from_slice(&chunk[..take]);
            self.read += take;
            chunk = &chunk[take..];
            if self.read < 5 {
                continue;
            }
            self.read = 0;
            match self.header[0] {
                COMPRESSED if !matches!(codec, Codec::Gzip | Codec::Deflate) => {
                    return Err(Withheld::Compressed);
                }
                MESSAGE | COMPRESSED => {
                    self.messages += 1;
                    if self.messages > 1 {
                        return Err(Withheld::Streaming);
                    }
                }
                TRAILERS | END_OF_STREAM => {}
                _ => return Err(Withheld::Malformed),
            }
            let [_, a, b, c, d] = self.header;
            self.remaining = u32::from_be_bytes([a, b, c, d]) as usize;
            if self.out.len() + 5 + self.remaining > max_size {
                return Err(Withheld::TooLarge);
            }
            // Its length written once it ends, a compressed one's flag
            // cleared.
            self.start = self.out.len();
            grow(&mut self.out, 5, 0, max_size);
            self.out.extend_from_slice(&self.header);
            if self.header[0] == COMPRESSED {
                self.out[self.start] = MESSAGE;
            }
            let payload = self.out.len();
            match self.header[0] {
                MESSAGE => self.message = Some(Message::new(payload)),
                COMPRESSED => {
                    let sink = Sink {
                        message: Message::new(payload),
                        out: std::mem::take(&mut self.out),
                        rules: rules.clone(),
                        room: max_size.saturating_sub(payload),
                        inflated: 0,
                        failed: None,
                    };
                    self.inflating = Some(Box::new(match codec {
                        Codec::Gzip => Inflating::Gzip(flate2::write::GzDecoder::new(sink)),
                        _ => Inflating::Deflate(flate2::write::ZlibDecoder::new(sink)),
                    }));
                }
                _ => {}
            }
            self.in_payload = true;
            if self.remaining == 0 {
                self.complete(rules, trailers)?;
            }
        }
        Ok(())
    }

    /// Reads `bytes` of the current frame's payload.
    fn payload(&mut self, bytes: &[u8], rules: &Rules, max_size: usize) -> Result<(), Withheld> {
        if let Some(inflating) = &mut self.inflating {
            return inflating.write(bytes);
        }
        match &mut self.message {
            Some(message) => {
                grow(&mut self.out, bytes.len(), REDACTION, max_size);
                message.push(rules, bytes, &mut self.out)?
            }
            None => {
                grow(&mut self.out, bytes.len(), 0, max_size);
                self.out.extend_from_slice(bytes)
            }
        }
        Ok(())
    }

    /// Records the frame whose payload is whole: a message ended, a
    /// compressed one inflated, its length written.
    fn complete(&mut self, rules: &Rules, trailers: &TrailerPolicy) -> Result<(), Withheld> {
        self.in_payload = false;
        let payload = self.start + 5;
        if let Some(inflating) = self.inflating.take() {
            let mut sink = inflating.finish()?;
            sink.message.finish(rules, &mut sink.out)?;
            self.out = sink.out;
        } else if let Some(message) = self.message.take() {
            message.finish(rules, &mut self.out)?;
        } else {
            match self.header[0] {
                TRAILERS if is_header_lines(&self.out[payload..]) => {
                    let end = self.out.len();
                    trailers.redact(&mut self.out, payload, end)?;
                }
                END_OF_STREAM if is_json(&self.out[payload..]) => {}
                _ => return Err(Withheld::Malformed),
            }
        }
        let len = u32::try_from(self.out.len() - payload).map_err(|_| Withheld::TooLarge)?;
        self.out[self.start + 1..payload].copy_from_slice(&len.to_be_bytes());
        Ok(())
    }

    /// The frames recorded, once they ended: a frame cut short is
    /// malformed.
    fn finish(self) -> Result<Vec<u8>, Withheld> {
        if self.read > 0 || self.in_payload {
            return Err(Withheld::Malformed);
        }
        Ok(self.out)
    }

    fn held(&self) -> usize {
        self.out.capacity()
    }
}

/// A compressed frame's payload, inflated as it comes into its message.
#[derive(Debug)]
enum Inflating {
    Gzip(flate2::write::GzDecoder<Sink>),
    Deflate(flate2::write::ZlibDecoder<Sink>),
}

impl Inflating {
    fn write(&mut self, bytes: &[u8]) -> Result<(), Withheld> {
        let written = match self {
            Inflating::Gzip(d) => d.write_all(bytes),
            Inflating::Deflate(d) => d.write_all(bytes),
        };
        written.map_err(|_| self.sink().failed.unwrap_or(Withheld::Malformed))
    }

    fn sink(&self) -> &Sink {
        match self {
            Inflating::Gzip(d) => d.get_ref(),
            Inflating::Deflate(d) => d.get_ref(),
        }
    }

    /// The inflated message's sink, once the payload ended: it must have
    /// inflated whole.
    fn finish(self) -> Result<Sink, Withheld> {
        let failed = self.sink().failed;
        let finished = match self {
            Inflating::Gzip(d) => d.finish(),
            Inflating::Deflate(d) => d.finish(),
        };
        finished.map_err(|_| failed.unwrap_or(Withheld::Malformed))
    }
}

/// Where a compressed frame inflates to: its message, writing to the
/// recorded copy, no more than `room` bytes of it.
#[derive(Debug)]
struct Sink {
    message: Message,
    out: Vec<u8>,
    rules: Arc<Rules>,
    room: usize,
    inflated: usize,
    failed: Option<Withheld>,
}

impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.failed.is_some() {
            return Err(std::io::Error::other("recorded"));
        }
        self.inflated += buf.len();
        let outcome = match self.inflated > self.room {
            true => Err(Withheld::TooLarge),
            false => self
                .message
                .push(&self.rules, buf, &mut self.out)
                .map_err(Withheld::from),
        };
        match outcome {
            Ok(()) => Ok(buf.len()),
            Err(why) => {
                self.failed = Some(why);
                Err(std::io::Error::other("recorded"))
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Whether `payload` is gRPC-Web trailers: header lines, `name: value`,
/// each ended by CRLF.
fn is_header_lines(payload: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(payload) else {
        return false;
    };
    if text.is_empty() {
        return true;
    }
    let Some(lines) = text.strip_suffix("\r\n") else {
        return false;
    };
    lines.split("\r\n").all(|line| match line.split_once(':') {
        Some((name, value)) => {
            !name.is_empty()
                && name.bytes().all(|c| c.is_ascii_graphic())
                && value
                    .bytes()
                    .all(|c| c == b'\t' || (b' '..=b'~').contains(&c))
        }
        None => false,
    })
}

/// gRPC-Web text: base64 over frames, read as it comes.
#[derive(Debug, Default)]
struct Base64 {
    /// The current four characters, as far as read.
    quantum: [u8; 4],
    read: usize,
    /// The decoded frames.
    frames: Frames,
}

impl Base64 {
    fn push(
        &mut self,
        chunk: &[u8],
        rules: &Arc<Rules>,
        max_size: usize,
        codec: Codec,
        trailers: &TrailerPolicy,
    ) -> Result<(), Withheld> {
        for &c in chunk {
            self.quantum[self.read] = c;
            self.read += 1;
            if self.read < 4 {
                continue;
            }
            self.read = 0;
            let (bytes, len) = decode_quantum(self.quantum).ok_or(Withheld::Malformed)?;
            self.frames
                .push(&bytes[..len], rules, max_size, codec, trailers)?;
        }
        Ok(())
    }

    /// The recorded copy, in base64 again, once the body ended.
    fn finish(self) -> Result<Vec<u8>, Withheld> {
        if self.read > 0 {
            return Err(Withheld::Malformed);
        }
        let mut out = self.frames.finish()?;
        encode_in_place(&mut out);
        Ok(out)
    }
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The six bits base64's character `c` stands for.
fn sextet(c: u8) -> Option<u8> {
    Some(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => return None,
    })
}

/// The bytes four base64 characters stand for, and how many: padding ends
/// a chunk.
#[doc(hidden)]
pub fn decode_quantum(q: [u8; 4]) -> Option<([u8; 3], usize)> {
    let pads = q.iter().rev().take_while(|&&c| c == b'=').count();
    if pads > 2 {
        return None;
    }
    let mut bits = 0u32;
    for &c in &q[..4 - pads] {
        bits = (bits << 6) | u32::from(sextet(c)?);
    }
    bits <<= 6 * pads;
    let [_, a, b, c] = bits.to_be_bytes();
    Some(([a, b, c], 3 - pads))
}

/// `buf` in base64, padded, in place: each group of three bytes is encoded
/// from the last, its four characters never reaching a group still to be
/// read.
#[doc(hidden)]
pub fn encode_in_place(buf: &mut Vec<u8>) {
    let len = buf.len();
    let groups = len.div_ceil(3);
    buf.reserve_exact(groups * 4 - len);
    buf.resize(groups * 4, 0);
    for i in (0..groups).rev() {
        let n = (len - i * 3).min(3);
        let mut b = [0u8; 3];
        b[..n].copy_from_slice(&buf[i * 3..i * 3 + n]);
        let bits = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for j in 0..4 {
            buf[i * 4 + j] = if j <= n {
                ALPHABET[((bits >> (18 - 6 * j)) & 0x3f) as usize]
            } else {
                b'='
            };
        }
    }
}
