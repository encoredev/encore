//! Redacting Sensitive Values in protobuf messages, binary format, by the
//! field paths of a route's protobuf rules, as the bytes pass.
//!
//! The binary format is walked by field number. A field a path ends at is
//! replaced so the message still decodes against its schema: a string or
//! bytes value by `[REDACTED]`, a varint by 0, a fixed-width number by
//! zeros, its tag kept, so a reader sees the field present. Any other
//! length-delimited value (a message, a map entry, packed numbers) is left
//! out: `[REDACTED]` would not decode as one, so a redacted map has no
//! entries, packed numbers none, and a message field reads as unset. Every
//! occurrence of a field is redacted: each element of a repeated one. A map
//! step goes on into each entry's value, field 2 ([`ProtoPath`]).
//!
//! Fields no path reaches are copied straight to the recorded copy, a
//! message among them unread. One a path goes on through is read, its
//! length written once it ends, the only output held: what it holds may
//! shrink or grow. Of the input, no more than a tag or a length is held.
//!
//! Bytes that are not the wire format at the top level are
//! [`Error::Syntax`]; within a message a path goes on through, and a path
//! going on through a field that holds no message, [`Error::Shape`]. So is
//! nesting deeper than [`MAX_DEPTH`].
//!
//! Proto JSON is a JSON document: its route's JSON rules read it
//! ([`super::json`]).

use super::ProtoPath;

/// What a redacted length-delimited value is replaced with.
pub const REDACTED: &[u8] = b"[REDACTED]";

/// How deep the messages a path goes on through nest before one is refused.
pub const MAX_DEPTH: usize = 256;

/// Why a message cannot be redacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// It is not the wire format.
    Syntax,
    /// A path goes on through a field that holds no message, or one that is
    /// not the wire format, or too deep.
    Shape,
}

/// The paths under way in a message: each path's index and how many of its
/// numbers lead there, fewer than all.
type Active = Vec<(u16, u16)>;

/// A binary message's reader, fed its bytes as they come.
#[derive(Debug)]
pub struct Protobuf {
    root: Active,
    /// The messages a path goes on through, innermost last.
    open: Vec<Open>,
    field: Field,
    /// Whether a path ends at the message itself: it is `[REDACTED]`, the
    /// rest read but not copied.
    whole: bool,
    /// Its bytes read: those before a failure, and the one failing.
    read: usize,
}

#[derive(Debug)]
struct Open {
    /// Its bytes still to come.
    remaining: u64,
    active: Active,
    /// Where its content begins in the recorded copy.
    content_at: usize,
    /// Its length as read, and as it was written.
    len: u64,
    raw_len: Varint,
}

/// A varint as read: its value and its bytes.
#[derive(Debug, Clone, Copy, Default)]
struct Varint {
    value: u64,
    bytes: [u8; 10],
    n: u8,
}

impl Varint {
    /// Adds `c`; whether the varint is whole.
    fn push(&mut self, c: u8) -> Result<bool, ()> {
        if self.n == 10 || (self.n == 9 && c > 1) {
            return Err(());
        }
        self.value |= u64::from(c & 0x7f) << (7 * self.n);
        self.bytes[self.n as usize] = c;
        self.n += 1;
        Ok(c & 0x80 == 0)
    }

    fn bytes(&self) -> &[u8] {
        &self.bytes[..self.n as usize]
    }
}

#[derive(Debug)]
enum Field {
    Tag(Varint),
    /// A varint value, copied or not.
    Varint {
        emit: bool,
        value: Varint,
    },
    /// A fixed-width value's bytes still to come.
    Fixed {
        left: u8,
        emit: bool,
    },
    /// A length, and what follows it.
    Len {
        len: Varint,
        then: Then,
    },
    /// A length-delimited value's bytes still to come.
    Data {
        left: u64,
        emit: bool,
    },
}

#[derive(Debug)]
enum Then {
    /// Copied: the length and the value.
    Copy,
    /// Dropped: the field's replacement, if any, is written.
    Skip,
    /// A message the paths go on through.
    Enter(Active),
}

impl Protobuf {
    /// A reader redacting the values at `paths`, writing to `out` from
    /// here.
    pub fn new(paths: &[ProtoPath], out: &mut Vec<u8>) -> Self {
        let whole = paths.iter().any(|p| p.numbers.is_empty());
        if whole {
            out.extend_from_slice(REDACTED);
        }
        Protobuf {
            root: (0..paths.len()).map(|p| (p as u16, 0)).collect(),
            open: Vec::new(),
            field: Field::Tag(Varint::default()),
            whole,
            read: 0,
        }
    }

    /// Reads `chunk`, the message's next bytes, writing its recorded copy
    /// to `out`.
    pub fn push(
        &mut self,
        paths: &[ProtoPath],
        mut chunk: &[u8],
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        while let Some((&c, rest)) = chunk.split_first() {
            if let Field::Data { left, emit } = &mut self.field {
                // The length was checked against the enclosing message.
                // Copy or skip this payload up to the field or chunk boundary.
                let n = (*left).min(chunk.len() as u64) as usize;
                if *emit && !self.whole {
                    match &chunk[..n] {
                        [byte] => out.push(*byte),
                        bytes => out.extend_from_slice(bytes),
                    }
                }
                self.read += n;
                if let Some(top) = self.open.last_mut() {
                    top.remaining -= n as u64;
                }
                *left -= n as u64;
                if *left == 0 {
                    self.field_done(out);
                }
                chunk = &chunk[n..];
            } else {
                self.read += 1;
                self.byte(paths, c, out)?;
                chunk = rest;
            }
        }
        Ok(())
    }

    /// Its bytes read: those before a failure, and the one failing.
    pub fn read(&self) -> usize {
        self.read
    }

    /// Ends the message: it must end between fields, outside any message a
    /// path went on through.
    pub fn finish(&mut self) -> Result<(), Error> {
        match (&self.field, self.open.is_empty()) {
            (Field::Tag(t), true) if t.n == 0 => Ok(()),
            _ => Err(self.error()),
        }
    }

    /// What a failure is where the reader is.
    fn error(&self) -> Error {
        match self.open.is_empty() {
            true => Error::Syntax,
            false => Error::Shape,
        }
    }

    fn byte(&mut self, paths: &[ProtoPath], c: u8, out: &mut Vec<u8>) -> Result<(), Error> {
        let syntax = self.error();
        if let Some(top) = self.open.last_mut() {
            top.remaining = top.remaining.checked_sub(1).ok_or(syntax)?;
        }
        let copy = !self.whole;
        match &mut self.field {
            Field::Tag(tag) => {
                if tag.push(c).map_err(|()| syntax)? {
                    let tag = *tag;
                    self.decide(paths, tag, out)?;
                }
            }
            Field::Varint { emit, value } => {
                let done = value.push(c).map_err(|()| syntax)?;
                if *emit && copy {
                    out.push(c);
                }
                if done {
                    self.field_done(out);
                }
            }
            Field::Fixed { left, emit } => {
                if *emit && copy {
                    out.push(c);
                }
                *left -= 1;
                if *left == 0 {
                    self.field_done(out);
                }
            }
            Field::Len { len, then } => {
                if !len.push(c).map_err(|()| syntax)? {
                    return Ok(());
                }
                let (len, then) = (*len, std::mem::replace(then, Then::Skip));
                let value = len.value;
                if self.open.last().is_some_and(|top| value > top.remaining) {
                    return Err(syntax);
                }
                match then {
                    Then::Copy => {
                        if copy {
                            out.extend_from_slice(len.bytes());
                        }
                        self.data(value, true, out);
                    }
                    Then::Skip => self.data(value, false, out),
                    Then::Enter(active) => {
                        if self.open.len() >= MAX_DEPTH {
                            return Err(Error::Shape);
                        }
                        if let Some(top) = self.open.last_mut() {
                            top.remaining -= value;
                        }
                        self.open.push(Open {
                            remaining: value,
                            active,
                            content_at: out.len(),
                            len: value,
                            raw_len: len,
                        });
                        self.field = Field::Tag(Varint::default());
                        self.close_ended(out);
                    }
                }
            }
            Field::Data { .. } => unreachable!("payload consumed in push"),
        }
        Ok(())
    }

    /// A length-delimited value `len` bytes long follows, copied or not.
    fn data(&mut self, len: u64, emit: bool, out: &mut Vec<u8>) {
        match len {
            0 => self.field_done(out),
            left => self.field = Field::Data { left, emit },
        }
    }

    /// How the field `tag` begins is read: copied, redacted, or gone on
    /// through.
    fn decide(&mut self, paths: &[ProtoPath], tag: Varint, out: &mut Vec<u8>) -> Result<(), Error> {
        let (number, wire) = (tag.value >> 3, (tag.value & 7) as u8);
        if number == 0 || number > 0x1fff_ffff || !matches!(wire, 0 | 1 | 2 | 5) {
            // Groups are deprecated, and wire types 6 and 7 do not exist.
            return Err(self.error());
        }
        let number = number as u32;
        let copy = !self.whole;
        let active = match self.open.last() {
            Some(top) => &top.active,
            None => &self.root,
        };
        // Whether a path ends here, and whether one ending here leaves its
        // value out; and the paths going on.
        let mut ends: Option<bool> = None;
        let mut next = Vec::new();
        if copy {
            for &(p, d) in active {
                let path = &paths[p as usize];
                if path.numbers[d as usize] != number {
                    continue;
                }
                if d as usize + 1 == path.numbers.len() {
                    ends = Some(ends.unwrap_or(false) | path.leaves_out);
                } else {
                    next.push((p, d + 1));
                }
            }
        }
        let mut emit = |bytes: &[u8]| {
            if copy {
                out.extend_from_slice(bytes);
            }
        };
        self.field = match (ends, next.is_empty(), wire) {
            (None, true, _) => {
                emit(tag.bytes());
                match wire {
                    0 => Field::Varint {
                        emit: true,
                        value: Varint::default(),
                    },
                    1 => Field::Fixed {
                        left: 8,
                        emit: true,
                    },
                    5 => Field::Fixed {
                        left: 4,
                        emit: true,
                    },
                    _ => Field::Len {
                        len: Varint::default(),
                        then: Then::Copy,
                    },
                }
            }
            // The value replaced, its tag kept; or, left out, the field.
            (Some(leaves_out), _, _) => match wire {
                0 => {
                    emit(tag.bytes());
                    emit(&[0]);
                    Field::Varint {
                        emit: false,
                        value: Varint::default(),
                    }
                }
                1 => {
                    emit(tag.bytes());
                    emit(&[0; 8]);
                    Field::Fixed {
                        left: 8,
                        emit: false,
                    }
                }
                5 => {
                    emit(tag.bytes());
                    emit(&[0; 4]);
                    Field::Fixed {
                        left: 4,
                        emit: false,
                    }
                }
                _ => {
                    if !leaves_out {
                        emit(tag.bytes());
                        emit(&[REDACTED.len() as u8]);
                        emit(REDACTED);
                    }
                    Field::Len {
                        len: Varint::default(),
                        then: Then::Skip,
                    }
                }
            },
            (None, false, 2) => {
                emit(tag.bytes());
                Field::Len {
                    len: Varint::default(),
                    then: Then::Enter(next),
                }
            }
            // A path through a field that holds no message: not the message
            // its rules describe.
            (None, false, _) => return Err(Error::Shape),
        };
        Ok(())
    }

    /// A field ended: the messages it ends are closed.
    fn field_done(&mut self, out: &mut Vec<u8>) {
        self.field = Field::Tag(Varint::default());
        self.close_ended(out);
    }

    /// Closes each innermost message whose bytes have all come, writing its
    /// length: as it was read, if what it holds is as long as it was.
    fn close_ended(&mut self, out: &mut Vec<u8>) {
        while let Some(top) = self.open.last() {
            if top.remaining > 0 {
                return;
            }
            let top = self.open.pop().expect("an open message");
            if self.whole {
                continue;
            }
            let new_len = (out.len() - top.content_at) as u64;
            let mut fresh = Varint::default();
            let bytes = match new_len == top.len {
                true => top.raw_len.bytes(),
                false => {
                    let mut v = new_len;
                    loop {
                        let byte = (v & 0x7f) as u8;
                        v >>= 7;
                        let more = v > 0;
                        let _ = fresh.push(byte | if more { 0x80 } else { 0 });
                        if !more {
                            break;
                        }
                    }
                    fresh.bytes()
                }
            };
            out.splice(top.content_at..top.content_at, bytes.iter().copied());
        }
    }
}

/// `message`, whole, with the values at `paths` redacted.
pub fn binary(message: &[u8], paths: &[ProtoPath]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(message.len());
    let mut reader = Protobuf::new(paths, &mut out);
    reader.push(paths, message, &mut out)?;
    reader.finish()?;
    Ok(out)
}

/// Whether `message` is wire-valid to its end.
pub fn is_message(message: &[u8]) -> bool {
    binary(message, &[]).is_ok()
}

#[cfg(test)]
mod tests;
