//! Redacting the Sensitive Values of a message from the copy of a body
//! telemetry records (telemetry ADR 0009), as its bytes pass. The bytes sent
//! upstream are never touched.
//!
//! A message's content decides its format, not its content type. Its first
//! byte rules formats out: `{` or `[` is JSON; one no JSON value starts with
//! (whitespace, `"`, a digit, `-`, `t`, `f`, `n` do) is not JSON, one no form
//! starts with ([`form::can_start`]) not a form. The formats its rules list
//! and its first byte leaves are read in turn, strictest first: JSON, a
//! form, protobuf's binary format. While one remains after the one read, a
//! copy of what was read is kept, up to [`REPLAY_LIMIT`]: should the message
//! stop being that format within that, the copy is read again as the next,
//! the output dropped; past it, it is that
//! format. A message no format its rules list reads, or that stops being its
//! format within its first [`REPLAY_LIMIT`] bytes, is
//! [`Unreadable::Unrecognized`]; one that stops later, or that is its format
//! but not the shape its paths describe, [`Unreadable::Malformed`]. Shape
//! errors inside JSON objects and arrays never retry another format.
//!
//! Each reader copies what it does not redact byte for byte, holding none
//! of its input: [`json`] by scrub paths, [`form`] by field names,
//! [`protobuf`] by field numbers. The recorded copy does not depend on how
//! the bytes are chunked.

use std::collections::VecDeque;

use crate::pb::{FieldPath, FormRules, RedactionRules};
use crate::scrub::{self, Path};

/// How a body is recorded: in each format its route lists, by its rules, in
/// the order it is read as them, strictest first; withheld in any other. No
/// rules: recorded as sent, whatever its format. Withholding overrides formats.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rules {
    /// JSON's: typed paths selecting its Sensitive Values.
    pub json: Option<Vec<Path>>,
    /// Protobuf's: the paths to its Sensitive Values, by field number.
    pub protobuf: Option<Vec<ProtoPath>>,
    /// A form's: sensitive fields, or the entire form.
    pub form: Option<FormRules>,
    /// Omit body bytes from telemetry.
    pub omit: bool,
}

/// A path to a Sensitive Value in a protobuf message, binary format, as
/// field numbers: a step into a map's values goes on through each entry's
/// value, field 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoPath {
    pub numbers: Vec<u32>,
    /// Whether a length-delimited value it ends at is left out rather than
    /// replaced by `[REDACTED]`: one that is not a string or bytes.
    pub leaves_out: bool,
}

/// The field number of a map entry's value.
const MAP_VALUE: u32 = 2;

impl ProtoPath {
    /// `path` as field numbers.
    pub fn of(path: &FieldPath) -> Self {
        use crate::pb::FieldType;
        let last = path.elements.len().saturating_sub(1);
        ProtoPath {
            numbers: path
                .elements
                .iter()
                .enumerate()
                .flat_map(|(i, e)| {
                    let into_values = e.value_type.is_some() && i < last;
                    std::iter::once(e.field_number as u32).chain(into_values.then_some(MAP_VALUE))
                })
                .collect(),
            leaves_out: path.elements.last().is_some_and(|e| {
                !matches!(
                    FieldType::try_from(e.field_type),
                    Ok(FieldType::String | FieldType::Bytes)
                )
            }),
        }
    }
}

impl Rules {
    /// The rules `listed` gives; none, the body not recorded, when an entry
    /// names no rule or a scrub path is invalid. A format listed twice
    /// keeps its first rules: a runtime config with any of these does not
    /// load (`encore_runtimecfg::check_routes`).
    pub fn listed(listed: &[RedactionRules]) -> Option<Self> {
        use crate::pb::redaction_rules::Rules as Listed;
        let mut rules = Rules::default();
        for entry in listed {
            match entry.rules.as_ref()? {
                Listed::Omit(_) => rules.omit = true,
                Listed::Protobuf(p) => {
                    if rules.protobuf.is_none() {
                        rules.protobuf = Some(p.paths.iter().map(ProtoPath::of).collect());
                    }
                }
                Listed::Json(j) => {
                    if rules.json.is_none() {
                        for path in &j.paths {
                            scrub::validate(path).ok()?;
                        }
                        rules.json = Some(j.paths.clone());
                    }
                }
                Listed::Form(f) => {
                    rules.form.get_or_insert_with(|| f.clone());
                }
            }
        }
        Some(rules)
    }

    /// Rules of JSON and protobuf alone.
    pub fn of(json: Option<Vec<Path>>, protobuf: Option<Vec<ProtoPath>>) -> Self {
        Rules {
            json,
            protobuf,
            form: None,
            omit: false,
        }
    }

    /// Whether it has no rules: the body is recorded as sent, whatever
    /// its format.
    pub fn is_empty(&self) -> bool {
        !self.omit && self.json.is_none() && self.protobuf.is_none() && self.form.is_none()
    }
}

pub mod form;
pub mod json;
pub mod protobuf;

/// The most of a message kept to be read again as another format.
pub const REPLAY_LIMIT: usize = 1024;

/// Why a message cannot be recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unreadable {
    /// It is none of the formats the rules read.
    Unrecognized,
    /// It is a format the rules read, but its Sensitive Values' paths go
    /// through a value of another shape, or it stopped being that format
    /// past [`REPLAY_LIMIT`].
    Malformed,
}

/// A format a message is read as, strictest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Json,
    Form,
    Protobuf,
}

/// A failure to read a message as one format: not the format, or, of
/// another shape than its paths describe.
#[derive(Debug, Clone, Copy)]
struct Fail {
    shape: bool,
}

/// One format's reader.
#[derive(Debug)]
enum Reader {
    Json(Box<json::Json>),
    Form(Box<form::Form>),
    Protobuf(Box<protobuf::Protobuf>),
}

impl Reader {
    fn new(format: Format, rules: &Rules, out: &mut Vec<u8>) -> Self {
        match format {
            Format::Json => Reader::Json(Box::new(json::Json::new(json_paths(rules)))),
            Format::Form => Reader::Form(Box::new(form::Form::new(
                fields(rules),
                rules.form.as_ref().is_some_and(|f| f.whole),
            ))),
            Format::Protobuf => {
                Reader::Protobuf(Box::new(protobuf::Protobuf::new(paths(rules), out)))
            }
        }
    }

    fn push(&mut self, rules: &Rules, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), Fail> {
        match self {
            Reader::Json(r) => r.push(json_paths(rules), chunk, out).map_err(json_fail),
            Reader::Form(r) => r.push(fields(rules), chunk, out).map_err(form_fail),
            Reader::Protobuf(r) => r.push(paths(rules), chunk, out).map_err(protobuf_fail),
        }
    }

    fn finish(&mut self) -> Result<(), Fail> {
        match self {
            Reader::Json(r) => r.finish().map_err(json_fail),
            Reader::Form(r) => r.finish().map_err(form_fail),
            Reader::Protobuf(r) => r.finish().map_err(protobuf_fail),
        }
    }

    /// Its bytes read: those before a failure, and the one failing.
    fn read(&self) -> usize {
        match self {
            Reader::Json(r) => r.read(),
            Reader::Form(r) => r.read(),
            Reader::Protobuf(r) => r.read(),
        }
    }
}

fn json_paths(rules: &Rules) -> &[Path] {
    rules.json.as_deref().unwrap_or_default()
}

fn fields(rules: &Rules) -> &[String] {
    rules.form.as_ref().map_or(&[], |f| f.fields.as_slice())
}

fn paths(rules: &Rules) -> &[ProtoPath] {
    rules.protobuf.as_deref().unwrap_or_default()
}

fn json_fail(e: json::Error) -> Fail {
    Fail {
        shape: e == json::Error::Shape,
    }
}

fn form_fail(_: form::Error) -> Fail {
    Fail { shape: false }
}

fn protobuf_fail(e: protobuf::Error) -> Fail {
    Fail {
        shape: e == protobuf::Error::Shape,
    }
}

/// One message's reader, fed its bytes as they come, writing its redacted
/// copy to the end of an output buffer.
#[derive(Debug)]
pub struct Message {
    /// Where its copy begins in the output.
    base: usize,
    /// Whether a format it was read as found it of another shape than its
    /// paths describe: read as no other, it is malformed.
    shaped: bool,
    state: State,
}

#[derive(Debug)]
enum State {
    /// Nothing read yet.
    Start,
    /// Read as one format; while another remains, what was read of it.
    Reading {
        reader: Reader,
        replay: Option<Vec<u8>>,
        next: VecDeque<Format>,
    },
    Failed(Unreadable),
}

impl Message {
    /// A message whose copy begins at `base` in the output.
    pub fn new(base: usize) -> Self {
        Message {
            base,
            shaped: false,
            state: State::Start,
        }
    }

    /// Reads `chunk`, the message's next bytes, writing to `out`.
    pub fn push(
        &mut self,
        rules: &Rules,
        chunk: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), Unreadable> {
        let outcome = self.read(rules, chunk, out);
        if let Err(why) = outcome {
            self.state = State::Failed(why);
        }
        outcome
    }

    /// Ends the message.
    pub fn finish(mut self, rules: &Rules, out: &mut Vec<u8>) -> Result<(), Unreadable> {
        loop {
            match &mut self.state {
                // Empty: a protobuf message with no fields.
                State::Start => {
                    return match rules.protobuf {
                        Some(_) => Ok(()),
                        None => Err(Unreadable::Unrecognized),
                    };
                }
                State::Failed(why) => return Err(*why),
                State::Reading { reader, .. } => {
                    let Err(fail) = reader.finish() else {
                        return Ok(());
                    };
                    let at = reader.read();
                    self.fall_back(rules, fail, at, out)?;
                }
            }
        }
    }

    fn read(
        &mut self,
        rules: &Rules,
        mut chunk: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), Unreadable> {
        let Some(&first) = chunk.first() else {
            return Ok(());
        };
        if let State::Start = self.state {
            self.state = self.start(rules, first, out)?;
        }
        while !chunk.is_empty() {
            let State::Reading {
                reader,
                replay,
                next,
            } = &mut self.state
            else {
                let State::Failed(why) = self.state else {
                    unreachable!("started");
                };
                return Err(why);
            };
            // While another format remains, what is read is kept, up to the
            // limit; past it, the message is this format.
            let take = match replay {
                Some(copy) => (REPLAY_LIMIT - copy.len()).min(chunk.len()),
                None => chunk.len(),
            };
            let (now, rest) = chunk.split_at(take);
            if let Some(copy) = replay {
                copy.extend_from_slice(now);
            }
            match reader.push(rules, now, out) {
                Ok(()) => {
                    if replay.as_ref().is_some_and(|c| c.len() == REPLAY_LIMIT) {
                        *replay = None;
                        next.clear();
                    }
                    chunk = rest;
                }
                Err(fail) => {
                    let at = reader.read() - 1;
                    self.fall_back(rules, fail, at, out)?;
                    chunk = rest;
                }
            }
        }
        Ok(())
    }

    /// The reader of a message starting with `first`, and the formats left
    /// to read it as.
    fn start(&self, rules: &Rules, first: u8, out: &mut Vec<u8>) -> Result<State, Unreadable> {
        let certain_json = matches!(first, b'{' | b'[');
        let json = certain_json
            || matches!(
                first,
                b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n'
            );
        let mut next: VecDeque<Format> = [
            (Format::Json, json && rules.json.is_some()),
            (
                Format::Form,
                !certain_json && form::can_start(first) && rules.form.is_some(),
            ),
            (Format::Protobuf, !certain_json && rules.protobuf.is_some()),
        ]
        .into_iter()
        .filter_map(|(format, possible)| possible.then_some(format))
        .collect();
        let format = next.pop_front().ok_or(Unreadable::Unrecognized)?;
        Ok(State::Reading {
            reader: Reader::new(format, rules, out),
            replay: (!next.is_empty()).then(Vec::new),
            next,
        })
    }

    /// The format read failing as `fail` says at byte `at`: the copy kept is
    /// read again as the next format left, and the next, until one reads it;
    /// with none left, why the message cannot be recorded.
    fn fall_back(
        &mut self,
        rules: &Rules,
        mut fail: Fail,
        mut at: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), Unreadable> {
        let State::Reading {
            reader,
            replay,
            next,
        } = &mut self.state
        else {
            unreachable!("reading");
        };
        loop {
            if fail.shape && matches!(reader, Reader::Json(r) if r.in_container()) {
                return Err(Unreadable::Malformed);
            }
            self.shaped |= fail.shape;
            let (Some(copy), Some(format)) = (replay.as_ref(), next.pop_front()) else {
                return Err(match (self.shaped, at < REPLAY_LIMIT) {
                    (false, true) => Unreadable::Unrecognized,
                    _ => Unreadable::Malformed,
                });
            };
            out.truncate(self.base);
            *reader = Reader::new(format, rules, out);
            match reader.push(rules, copy, out) {
                Ok(()) => break,
                Err(f) => {
                    fail = f;
                    at = reader.read() - 1;
                }
            }
        }
        if next.is_empty() {
            *replay = None;
        }
        Ok(())
    }
}

/// `message`, whole, redacted by the rules of the format it is.
pub fn message(rules: &Rules, message: &[u8]) -> Result<Vec<u8>, Unreadable> {
    let mut out = Vec::with_capacity(message.len());
    let mut reader = Message::new(0);
    reader.push(rules, message, &mut out)?;
    reader.finish(rules, &mut out)?;
    Ok(out)
}

#[cfg(test)]
mod tests;
