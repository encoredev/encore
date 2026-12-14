//! Streaming JSON redaction by typed scrub paths. Arrays preserve the current
//! path; object members consume an entry. Keys are matched unescaped, exactly.
//! Duplicate keys are all selected. No document tree is retained.
//!
//! Invalid JSON is [`Error::Syntax`]. A path through a scalar other than null,
//! or nesting beyond [`MAX_DEPTH`], is [`Error::Shape`].

use crate::scrub::{self, Kind, Path};

/// What a redacted value is replaced with: the JSON string `"[REDACTED]"`.
pub const REPLACEMENT: &[u8] = b"\"[REDACTED]\"";

/// How deep arrays and objects nest before a document is refused.
pub const MAX_DEPTH: usize = 256;

/// Why a document cannot be redacted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// It is not JSON.
    Syntax,
    /// It is JSON, but not the shape its paths describe, or it nests too
    /// deep.
    Shape,
}

/// The paths under way at a value: each path's index and the index of
/// its next entry.
type Active = Vec<(usize, usize)>;

/// A JSON document's reader, fed its bytes as they come.
#[derive(Debug)]
pub struct Json {
    stack: Vec<Container>,
    lex: Lex,
    /// Where the value being redacted began: the depth, its output held
    /// back until it ends there.
    skip: Option<usize>,
    /// The paths under way at the next value, and whether one selects it.
    pending: Active,
    selected: bool,
    redacting_key: bool,
    /// The key being read, unescaped, up to `max_name` bytes and one more.
    key: Vec<u8>,
    /// A high surrogate the key's next escape must pair.
    high: Option<u32>,
    max_name: usize,
    utf8: Utf8,
    /// Its bytes read: those before a failure, and the one failing.
    read: usize,
}

#[derive(Debug)]
struct Container {
    object: bool,
    /// The paths under way at it.
    active: Active,
}

#[derive(Debug, Clone, Copy)]
enum Lex {
    /// A value: the root, an object member's, or an array's next element.
    Value,
    /// After `[`: an element or `]`.
    ArrayFirst,
    /// After `{`: a key or `}`.
    ObjectFirst,
    /// After `,` in an object: a key.
    Key,
    Colon,
    /// After a value in an object or array: `,` or its end.
    After,
    Str {
        key: bool,
        esc: Esc,
    },
    Num(Num),
    Lit {
        lit: &'static [u8],
        at: u8,
    },
    /// The root value read: whitespace only.
    End,
}

#[derive(Debug, Clone, Copy)]
enum Esc {
    None,
    Backslash,
    Hex { left: u8, unit: u32 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Num {
    Minus,
    Zero,
    Int,
    Dot,
    Frac,
    E,
    ESign,
    Exp,
}

impl Num {
    /// Whether a number may end here.
    fn whole(self) -> bool {
        matches!(self, Num::Zero | Num::Int | Num::Frac | Num::Exp)
    }

    /// The state after `c`, if it goes on.
    fn next(self, c: u8) -> Option<Num> {
        Some(match (self, c) {
            (Num::Minus, b'0') => Num::Zero,
            (Num::Minus, b'1'..=b'9') => Num::Int,
            (Num::Int, b'0'..=b'9') => Num::Int,
            (Num::Zero | Num::Int, b'.') => Num::Dot,
            (Num::Zero | Num::Int | Num::Frac, b'e' | b'E') => Num::E,
            (Num::Dot | Num::Frac, b'0'..=b'9') => Num::Frac,
            (Num::E, b'+' | b'-') => Num::ESign,
            (Num::E | Num::ESign | Num::Exp, b'0'..=b'9') => Num::Exp,
            _ => return None,
        })
    }
}

impl Json {
    /// A reader redacting what `paths` select.
    pub fn new(paths: &[Path]) -> Self {
        let pending = (0..paths.len())
            .filter(|&q| !paths[q].entries.is_empty())
            .map(|q| (q, 0))
            .collect();
        Json {
            stack: Vec::new(),
            lex: Lex::Value,
            skip: None,
            pending,
            selected: paths.iter().any(|q| q.entries.is_empty()),
            redacting_key: false,
            key: Vec::new(),
            high: None,
            max_name: paths.iter().map(scrub::longest_name).max().unwrap_or(0),
            utf8: Utf8::default(),
            read: 0,
        }
    }

    /// Reads `chunk`, the document's next bytes, writing its recorded copy
    /// to `out`.
    pub fn push(&mut self, paths: &[Path], chunk: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        let mut chunk = chunk;
        while !chunk.is_empty() {
            // An unescaped run of complete characters leaves the reader in
            // the same state. Keys still need to be matched against paths.
            if let Lex::Str {
                key: false,
                esc: Esc::None,
            } = self.lex
                && self.utf8.need == 0
            {
                let n = plain_prefix(chunk);
                if self.skip.is_none() {
                    out.extend_from_slice(&chunk[..n]);
                }
                self.read += n;
                chunk = &chunk[n..];
            }
            let Some((&c, rest)) = chunk.split_first() else {
                break;
            };
            chunk = rest;
            self.read += 1;
            if !self.utf8.push(c) {
                return Err(Error::Syntax);
            }
            self.byte(paths, c, out)?;
        }
        Ok(())
    }

    /// Whether a JSON object or array is being read.
    pub(super) fn in_container(&self) -> bool {
        !self.stack.is_empty()
    }

    /// Its bytes read: those before a failure, and the one failing.
    pub fn read(&self) -> usize {
        self.read
    }

    /// Ends the document: it must be whole.
    pub fn finish(&mut self) -> Result<(), Error> {
        if self.utf8.need > 0 {
            return Err(Error::Syntax);
        }
        match self.lex {
            Lex::End => Ok(()),
            Lex::Num(n) if n.whole() && self.stack.is_empty() => {
                self.end_value();
                Ok(())
            }
            _ => Err(Error::Syntax),
        }
    }

    fn byte(&mut self, paths: &[Path], c: u8, out: &mut Vec<u8>) -> Result<(), Error> {
        let ws = matches!(c, b' ' | b'\t' | b'\n' | b'\r');
        let emit = self.skip.is_none() && !self.redacting_key;
        match self.lex {
            Lex::Value
            | Lex::ArrayFirst
            | Lex::ObjectFirst
            | Lex::Key
            | Lex::Colon
            | Lex::After
            | Lex::End
                if ws => {}
            Lex::Value => return self.begin(paths, c, out),
            Lex::ArrayFirst if c == b']' => self.close(),
            Lex::ArrayFirst => {
                self.element();
                return self.begin(paths, c, out);
            }
            Lex::ObjectFirst if c == b'}' => self.close(),
            Lex::ObjectFirst | Lex::Key if c == b'"' => {
                self.key.clear();
                self.high = None;
                self.lex = Lex::Str {
                    key: true,
                    esc: Esc::None,
                };
                self.redacting_key = self.skip.is_none()
                    && self.stack.last().is_some_and(|top| {
                        top.active.iter().any(|&(p, e)| {
                            matches!(paths[p].entries[e].kind, Some(Kind::MapKey(_)))
                        })
                    });
                if self.redacting_key {
                    out.extend_from_slice(REPLACEMENT);
                    return Ok(());
                }
            }
            Lex::Colon if c == b':' => self.lex = Lex::Value,
            Lex::After => {
                let object = self.stack.last().map(|c| c.object);
                match (c, object) {
                    (b',', Some(true)) => self.lex = Lex::Key,
                    (b',', Some(false)) => {
                        self.element();
                        self.lex = Lex::Value;
                    }
                    (b'}', Some(true)) | (b']', Some(false)) => self.close(),
                    _ => return Err(Error::Syntax),
                }
            }
            Lex::Str { key, esc } => self.string(paths, key, esc, c)?,
            Lex::Num(n) => match n.next(c) {
                Some(n) => self.lex = Lex::Num(n),
                None if n.whole() => {
                    // The byte after a number is not of it.
                    self.end_value();
                    return self.byte(paths, c, out);
                }
                None => return Err(Error::Syntax),
            },
            Lex::Lit { lit, at } => {
                if lit[at as usize] != c {
                    return Err(Error::Syntax);
                }
                let at = at + 1;
                self.lex = Lex::Lit { lit, at };
                if at as usize == lit.len() {
                    self.end_value();
                }
            }
            _ => return Err(Error::Syntax),
        }
        if emit {
            out.push(c);
        }
        Ok(())
    }

    /// Reads `c`, the first byte of a value.
    fn begin(&mut self, paths: &[Path], c: u8, out: &mut Vec<u8>) -> Result<(), Error> {
        if !matches!(
            c,
            b'{' | b'[' | b'"' | b'-' | b'0'..=b'9' | b't' | b'f' | b'n'
        ) {
            return Err(Error::Syntax);
        }
        let active = std::mem::take(&mut self.pending);
        let selected = std::mem::replace(&mut self.selected, false);
        if self.skip.is_none() && selected {
            out.extend_from_slice(REPLACEMENT);
            self.skip = Some(self.stack.len());
        }
        let active = match self.skip {
            Some(_) => Vec::new(),
            None => active,
        };
        check_shape(paths, &active, c)?;
        let emit = self.skip.is_none() && !self.redacting_key;
        self.lex = match c {
            b'{' | b'[' => {
                if self.stack.len() >= MAX_DEPTH {
                    return Err(Error::Shape);
                }
                let object = c == b'{';
                self.stack.push(Container { object, active });
                match object {
                    true => Lex::ObjectFirst,
                    false => Lex::ArrayFirst,
                }
            }
            b'"' => Lex::Str {
                key: false,
                esc: Esc::None,
            },
            b'-' => Lex::Num(Num::Minus),
            b'0' => Lex::Num(Num::Zero),
            b'1'..=b'9' => Lex::Num(Num::Int),
            b't' => Lex::Lit {
                lit: b"true",
                at: 1,
            },
            b'f' => Lex::Lit {
                lit: b"false",
                at: 1,
            },
            b'n' => Lex::Lit {
                lit: b"null",
                at: 1,
            },
            _ => return Err(Error::Syntax),
        };
        if emit {
            out.push(c);
        }
        Ok(())
    }

    /// Reads `c` within a string, a key's when `key`.
    fn string(&mut self, paths: &[Path], key: bool, esc: Esc, c: u8) -> Result<(), Error> {
        let next = |esc| Lex::Str { key, esc };
        let pairing = key && self.high.is_some();
        match esc {
            Esc::None if pairing && c != b'\\' => return Err(Error::Syntax),
            Esc::None => match c {
                b'"' if key => {
                    self.key_end(paths);
                    self.redacting_key = false;
                    self.lex = Lex::Colon;
                }
                b'"' => self.end_value(),
                b'\\' => self.lex = next(Esc::Backslash),
                c if c < 0x20 => return Err(Error::Syntax),
                c => {
                    if key {
                        self.key_byte(c);
                    }
                }
            },
            Esc::Backslash if pairing && c != b'u' => return Err(Error::Syntax),
            Esc::Backslash => {
                let unescaped = match c {
                    b'"' => b'"',
                    b'\\' => b'\\',
                    b'/' => b'/',
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'u' => {
                        self.lex = next(Esc::Hex { left: 4, unit: 0 });
                        return Ok(());
                    }
                    _ => return Err(Error::Syntax),
                };
                if key {
                    self.key_byte(unescaped);
                }
                self.lex = next(Esc::None);
            }
            Esc::Hex { left, unit } => {
                let digit = (c as char).to_digit(16).ok_or(Error::Syntax)?;
                let unit = unit * 16 + digit;
                if left > 1 {
                    self.lex = next(Esc::Hex {
                        left: left - 1,
                        unit,
                    });
                    return Ok(());
                }
                self.lex = next(Esc::None);
                if key {
                    self.key_unit(unit)?;
                }
            }
        }
        Ok(())
    }

    /// Adds the UTF-16 code unit a key's `\u` escape names.
    fn key_unit(&mut self, unit: u32) -> Result<(), Error> {
        let c = match (self.high.take(), unit) {
            (None, 0xd800..=0xdbff) => {
                self.high = Some(unit);
                return Ok(());
            }
            (Some(high), 0xdc00..=0xdfff) => 0x10000 + ((high - 0xd800) << 10) + (unit - 0xdc00),
            (None, 0xdc00..=0xdfff) | (Some(_), _) => return Err(Error::Syntax),
            (None, unit) => unit,
        };
        let c = char::from_u32(c).ok_or(Error::Syntax)?;
        let mut buf = [0; 4];
        for &b in c.encode_utf8(&mut buf).as_bytes() {
            self.key_byte(b);
        }
        Ok(())
    }

    /// Adds `b` to the key, which keeps no more than one byte past the
    /// longest name.
    fn key_byte(&mut self, b: u8) {
        if self.key.len() <= self.max_name {
            self.key.push(b);
        }
    }

    /// The key is read: the paths under way at its value.
    fn key_end(&mut self, paths: &[Path]) {
        if self.skip.is_some() {
            return;
        }
        let Some(top) = self.stack.last() else {
            return;
        };
        let key = (self.key.len() <= self.max_name).then_some(self.key.as_slice());
        (self.pending, self.selected) = step(paths, &top.active, key);
    }

    /// Arrays preserve every path's next entry.
    fn element(&mut self) {
        if self.skip.is_none() {
            self.pending = self
                .stack
                .last()
                .map(|c| c.active.clone())
                .unwrap_or_default();
            self.selected = false;
        }
    }

    /// Closes the innermost object or array.
    fn close(&mut self) {
        self.stack.pop();
        self.end_value();
    }

    /// A value ended.
    fn end_value(&mut self) {
        if self.skip == Some(self.stack.len()) {
            self.skip = None;
        }
        self.lex = match self.stack.is_empty() {
            true => Lex::End,
            false => Lex::After,
        };
    }
}

/// Paths under way at an object member's value.
fn step(paths: &[Path], active: &Active, key: Option<&[u8]>) -> (Active, bool) {
    let mut next = Vec::new();
    let mut selected = false;
    for &(p, e) in active {
        let entries = &paths[p].entries;
        let matches = match &entries[e].kind {
            Some(Kind::ObjectField(f)) => key == Some(f.field_name.as_bytes()),
            Some(Kind::MapValue(_)) => true,
            _ => false,
        };
        if matches {
            if e + 1 == entries.len() {
                selected = true;
            } else {
                next.push((p, e + 1));
            }
        }
    }
    (next, selected)
}

/// Unfinished paths require a container or null.
fn check_shape(paths: &[Path], active: &Active, c: u8) -> Result<(), Error> {
    if !active.is_empty() && !matches!(c, b'{' | b'[' | b'n') {
        return Err(Error::Shape);
    }
    for &(p, e) in active {
        match &paths[p].entries[e].kind {
            None => return Err(Error::Shape),
            Some(Kind::MapKey(_)) if e + 1 != paths[p].entries.len() => return Err(Error::Shape),
            _ => {}
        }
    }
    Ok(())
}

/// The valid UTF-8 prefix that needs no special handling in a JSON string.
fn plain_prefix(input: &[u8]) -> usize {
    let mut bytes = input;
    let special = |&c: &u8| (c < 0x20) | (c == b'"') | (c == b'\\');

    // Most fields end within a few bytes.
    for (i, c) in input.iter().take(8).enumerate() {
        if !c.is_ascii() {
            break;
        }
        if special(c) {
            return i;
        }
    }

    // Check whole blocks without a branch per byte so the compiler can
    // vectorize the comparisons.
    while let Some((block, rest)) = bytes.split_first_chunk::<64>() {
        if block.iter().fold(false, |any, c| any | special(c)) {
            break;
        }
        bytes = rest;
    }
    let end = input.len() - bytes.len() + bytes.iter().position(special).unwrap_or(bytes.len());
    // Leave invalid or incomplete sequences to the streaming validator, which
    // tracks the exact failing byte and carries partial characters across chunks.
    match std::str::from_utf8(&input[..end]) {
        Ok(_) => end,
        Err(e) => e.valid_up_to(),
    }
}

/// A UTF-8 validator, fed a byte at a time.
#[derive(Debug, Default)]
struct Utf8 {
    /// Continuation bytes still to come, and the range the next must be in.
    need: u8,
    lo: u8,
    hi: u8,
}

impl Utf8 {
    fn push(&mut self, c: u8) -> bool {
        if self.need > 0 {
            if c < self.lo || c > self.hi {
                return false;
            }
            self.need -= 1;
            (self.lo, self.hi) = (0x80, 0xbf);
            return true;
        }
        (self.need, self.lo, self.hi) = match c {
            0x00..=0x7f => return true,
            0xc2..=0xdf => (1, 0x80, 0xbf),
            0xe0 => (2, 0xa0, 0xbf),
            0xe1..=0xec | 0xee..=0xef => (2, 0x80, 0xbf),
            0xed => (2, 0x80, 0x9f),
            0xf0 => (3, 0x90, 0xbf),
            0xf1..=0xf3 => (3, 0x80, 0xbf),
            0xf4 => (3, 0x80, 0x8f),
            _ => return false,
        };
        true
    }
}

/// `doc`, whole, with what `paths` select redacted.
pub fn redact(doc: &[u8], paths: &[Path]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(doc.len());
    let mut json = Json::new(paths);
    json.push(paths, doc, &mut out)?;
    json.finish()?;
    Ok(out)
}

/// Whether `doc` is one JSON value, valid UTF-8, with nothing after it but
/// whitespace.
pub fn is_json(doc: &[u8]) -> bool {
    redact(doc, &[]).is_ok()
}

#[cfg(test)]
mod tests;
