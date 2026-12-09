//! The encoding a [`Command`] and its reply cross a language boundary in: the
//! C ABI's (`src/ffi/cache.rs`), and any SDK binding that runs commands it
//! builds itself. One function then runs any command: the caller says which of
//! its arguments are keys, and the database's key prefix is applied to those.
//!
//! All integers are little-endian, and a `str` or `bytes` is a `u32` length
//! followed by that many bytes:
//!
//! ```text
//! command = flags:u8 operation:str name:str argc:u32 arg*
//!           flags: bit 0 set if the command writes
//!                  bit 1 set if the app named it itself (Command::raw),
//!                        when operation is ignored and bit 0 is the table's
//!                  bit 2 set if sent through a handle that can only read
//!           operation: what a trace calls it; name: what Redis does
//! arg     = kind:u8 bytes                 kind: 0 a value, 1 a key
//! batch   = count:u32 command*
//! keys    = count:u32 bytes*
//!
//! reply   = tag:u8 …
//!   0 nil
//!   1 integer   i64
//!   2 bulk      bytes
//!   3 status    bytes     a simple string; `OK` too
//!   4 array     count:u32 reply*
//!   5 map       count:u32 (reply reply)*
//!   6 set       count:u32 reply*
//!   7 double    f64
//!   8 boolean   u8
//!   9 error     bytes     the server's message, `WRONGTYPE Operation …`
//!  10 big number bytes    its decimal digits
//! ```
//!
//! A reply's aggregates nest at most [`MAX_REPLY_DEPTH`] deep; the command of
//! one nested deeper fails instead.

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use bb8_redis::redis::{self, Value};

use super::Command;

/// A command, encoded as the module docs describe. `None` if it is malformed,
/// or followed by anything.
pub fn decode_command(data: &[u8]) -> Option<Command> {
    whole(data, command)
}

/// A batch of commands. `None` if it is malformed.
pub fn decode_batch(data: &[u8]) -> Option<Vec<Command>> {
    whole(data, |r| {
        (0..r.count(MIN_COMMAND_LEN)?).map(|_| command(r)).collect()
    })
}

/// A list of keys or channels. `None` if it is malformed.
pub fn decode_list(data: &[u8]) -> Option<Vec<Vec<u8>>> {
    whole(data, |r| {
        (0..r.count(MIN_BYTES_LEN)?)
            .map(|_| r.bytes().map(<[u8]>::to_vec))
            .collect()
    })
}

/// How deeply a reply's aggregates may nest. Redis's own replies nest a few
/// levels, but a script's can nest as deeply as the script likes, and encoding
/// one recurses: past this it is refused rather than left to exhaust the stack.
pub const MAX_REPLY_DEPTH: usize = 128;

/// A reply nested deeper than [`MAX_REPLY_DEPTH`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the reply nests deeper than {MAX_REPLY_DEPTH} levels")]
pub struct ReplyTooDeep;

/// Appends the encoding of `value`, or fails if it nests deeper than
/// [`MAX_REPLY_DEPTH`], leaving `out` partly written.
pub fn encode_reply(out: &mut Vec<u8>, value: Value) -> Result<(), ReplyTooDeep> {
    encode_nested(out, value, 0)
}

/// [`encode_reply`], for a reply `depth` aggregates in.
fn encode_nested(out: &mut Vec<u8>, value: Value, depth: usize) -> Result<(), ReplyTooDeep> {
    match value {
        Value::Nil => out.push(0),
        Value::Int(n) => {
            out.push(1);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::BulkString(bytes) => {
            out.push(2);
            put_bytes(out, &bytes);
        }
        Value::VerbatimString { text, .. } => {
            out.push(2);
            put_bytes(out, text.as_bytes());
        }
        Value::SimpleString(text) => {
            out.push(3);
            put_bytes(out, text.as_bytes());
        }
        Value::Okay => {
            out.push(3);
            put_bytes(out, b"OK");
        }
        Value::Array(items) | Value::Push { data: items, .. } => {
            let depth = descend(depth)?;
            put_count(out, 4, items.len());
            for item in items {
                encode_nested(out, item, depth)?;
            }
        }
        Value::Map(pairs) => {
            let depth = descend(depth)?;
            put_count(out, 5, pairs.len());
            for (key, value) in pairs {
                encode_nested(out, key, depth)?;
                encode_nested(out, value, depth)?;
            }
        }
        Value::Attribute { data, .. } => encode_nested(out, *data, descend(depth)?)?,
        Value::Set(items) => {
            let depth = descend(depth)?;
            put_count(out, 6, items.len());
            for item in items {
                encode_nested(out, item, depth)?;
            }
        }
        Value::Double(n) => {
            out.push(7);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::Boolean(b) => {
            out.push(8);
            out.push(b as u8);
        }
        Value::ServerError(err) => {
            let message = match err.details() {
                Some(details) => format!("{} {details}", err.code()),
                None => err.code().to_string(),
            };
            encode_error(out, &message);
        }
        // Only RESP3 sends one, and the core speaks RESP2; its type also
        // depends on a feature of the `redis` crate, so it is written out
        // from how the crate prints it, `big-number(…)`.
        big @ Value::BigNumber(_) => {
            out.push(10);
            let text = format!("{big:?}");
            let digits = text
                .strip_prefix("big-number(")
                .and_then(|t| t.strip_suffix(')'))
                .unwrap_or(&text);
            put_bytes(out, digits.as_bytes());
        }
        // A kind of reply this encoding does not know, from a later
        // version of the crate: an error the caller can see, rather than
        // something it would misread.
        other => encode_error(out, &format!("ERR unsupported reply {other:?}")),
    }
    Ok(())
}

/// The depth one aggregate further in than `depth`, if that is not too deep.
fn descend(depth: usize) -> Result<usize, ReplyTooDeep> {
    if depth >= MAX_REPLY_DEPTH {
        return Err(ReplyTooDeep);
    }
    Ok(depth + 1)
}

/// Appends an error reply with `message`: for a binding that reports a
/// command the server rejected as the reply it is, rather than as a failure.
pub fn encode_error(out: &mut Vec<u8>, message: &str) {
    out.push(9);
    put_bytes(out, message.as_bytes());
}

/// A server error's message as Redis spells it: the code, then the details.
/// `None` for an error that is not the server's.
pub fn server_message(err: &redis::RedisError) -> Option<String> {
    match (err.code(), err.detail()) {
        (Some(code), Some(detail)) => Some(format!("{code} {detail}")),
        (Some(code), None) => Some(code.to_string()),
        (None, _) => None,
    }
}

/// Decodes all of `data` with `f`.
fn whole<T>(data: &[u8], f: impl FnOnce(&mut Reader<'_>) -> Option<T>) -> Option<T> {
    let mut reader = Reader(data);
    let value = f(&mut reader)?;
    reader.0.is_empty().then_some(value)
}

fn command(r: &mut Reader<'_>) -> Option<Command> {
    let flags = r.u8()?;
    let write = flags & 1 == 1;
    let operation = r.str()?;
    let name = r.str()?;
    let mut command = match flags & 2 == 2 {
        true => Command::raw(name),
        false => Command::new(intern(operation), name.to_owned(), write),
    };
    if flags & 4 == 4 {
        command = command.read_only();
    }
    for _ in 0..r.count(MIN_ARG_LEN)? {
        let kind = r.u8()?;
        let arg = r.bytes()?;
        command = match kind {
            0 => command.arg(arg),
            1 => command.key(arg),
            _ => return None,
        };
    }
    Some(command)
}

/// The fewest bytes a `command` takes: its flags, two empty strings and a
/// count of no arguments.
const MIN_COMMAND_LEN: usize = 1 + 4 + 4 + 4;
/// The fewest bytes an `arg` takes: its kind and an empty value.
const MIN_ARG_LEN: usize = 1 + 4;
/// The fewest bytes a `bytes` takes: an empty one's length.
const MIN_BYTES_LEN: usize = 4;

/// What a trace calls a command, which the core keeps for the life of the
/// process. The Go SDK's commands have about 140 between them, each leaked
/// once; a caller sending others gets them traced as [`OTHER_OPERATION`] once
/// [`MAX_OPERATIONS`] are kept, or if one is longer than
/// [`MAX_OPERATION_LEN`], so what is leaked stays bounded.
pub(crate) fn intern(operation: &str) -> &'static str {
    static OPERATIONS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    intern_in(OPERATIONS.get_or_init(Default::default), operation)
}

fn intern_in(operations: &Mutex<HashSet<&'static str>>, operation: &str) -> &'static str {
    let mut operations = operations.lock().unwrap();
    if let Some(operation) = operations.get(operation) {
        return operation;
    }
    if operation.len() > MAX_OPERATION_LEN || operations.len() >= MAX_OPERATIONS {
        return OTHER_OPERATION;
    }
    let operation: &'static str = Box::leak(operation.to_owned().into_boxed_str());
    operations.insert(operation);
    operation
}

/// How many operations [`intern`] keeps.
const MAX_OPERATIONS: usize = 1024;
/// The longest operation [`intern`] keeps.
const MAX_OPERATION_LEN: usize = 64;
/// What a command whose operation is not kept is traced as.
const OTHER_OPERATION: &str = "command";

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    fn str(&mut self) -> Option<&'a str> {
        std::str::from_utf8(self.bytes()?).ok()
    }

    /// A count of items each at least `min_len` bytes long, refused if the
    /// rest of the input could not hold that many: what decoding them takes
    /// is then bounded by the input, whatever the count says.
    fn count(&mut self, min_len: usize) -> Option<usize> {
        let count = self.u32()? as usize;
        (count <= self.0.len() / min_len).then_some(count)
    }
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn put_count(out: &mut Vec<u8>, tag: u8, count: usize) {
    out.push(tag);
    out.extend_from_slice(&(count as u32).to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_command(write: bool, operation: &str, name: &str, args: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = vec![write as u8];
        for s in [operation, name] {
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        out.extend_from_slice(&(args.len() as u32).to_le_bytes());
        for (kind, arg) in args {
            out.push(*kind);
            out.extend_from_slice(&(arg.len() as u32).to_le_bytes());
            out.extend_from_slice(arg);
        }
        out
    }

    #[test]
    fn a_command_decodes_with_its_keys_marked() {
        let data = encode_command(true, "Set", "SET", &[(1, b"k"), (0, b"v")]);
        let command = decode_command(&data).unwrap();
        assert!(command.is_write());
        assert_eq!(command.operation(), "Set");
        // The same name interns to the same string.
        assert!(std::ptr::eq(intern("Set"), command.operation()));
    }

    #[test]
    fn a_raw_command_takes_its_flags_from_the_table() {
        // Raw (bit 1): the operation sent is ignored, and the write bit too.
        let mut data = encode_command(true, "ignored", "GET", &[(1, b"k")]);
        data[0] = 2;
        let command = decode_command(&data).unwrap();
        assert!(command.is_raw());
        assert!(!command.is_write());
        assert_eq!(command.operation(), "get");
        // Through a handle that only reads (bit 2): refused when it writes.
        let mut data = encode_command(false, "", "SET", &[(1, b"k"), (0, b"v")]);
        data[0] = 2 | 4;
        let command = decode_command(&data).unwrap();
        assert!(command.is_write());
        assert!(
            command
                .refusal(super::super::command::Context::Database, false)
                .is_some()
        );
    }

    #[test]
    fn trailing_or_missing_bytes_are_malformed() {
        let mut data = encode_command(false, "Get", "GET", &[(1, b"k")]);
        data.push(0);
        assert!(decode_command(&data).is_none());
        data.truncate(data.len() - 2);
        assert!(decode_command(&data).is_none());
        let bad_kind = encode_command(false, "Get", "GET", &[(7, b"k")]);
        assert!(decode_command(&bad_kind).is_none());
    }

    #[test]
    fn operations_kept_for_the_process_are_bounded() {
        let operations = Mutex::default();
        let long = "x".repeat(MAX_OPERATION_LEN + 1);
        assert_eq!(intern_in(&operations, &long), OTHER_OPERATION);
        let kept = intern_in(&operations, "get");
        for i in 1..MAX_OPERATIONS {
            intern_in(&operations, &format!("operation {i}"));
        }
        assert_eq!(intern_in(&operations, "one too many"), OTHER_OPERATION);
        assert!(std::ptr::eq(intern_in(&operations, "get"), kept));
        assert_eq!(operations.lock().unwrap().len(), MAX_OPERATIONS);
    }

    #[test]
    fn a_count_the_input_cannot_hold_is_malformed() {
        let huge = u32::MAX.to_le_bytes();
        assert!(decode_batch(&huge).is_none());
        assert!(decode_list(&huge).is_none());
        let mut command = encode_command(false, "Get", "GET", &[]);
        let argc = command.len() - 4;
        command[argc..].copy_from_slice(&huge);
        assert!(decode_command(&command).is_none());

        // Items as short as they can be still decode.
        let mut list = 3u32.to_le_bytes().to_vec();
        list.extend_from_slice(&[0; 12]);
        assert_eq!(decode_list(&list).unwrap(), vec![Vec::<u8>::new(); 3]);
        let mut batch = 2u32.to_le_bytes().to_vec();
        batch.extend(encode_command(false, "", "", &[]).repeat(2));
        assert_eq!(decode_batch(&batch).unwrap().len(), 2);
    }

    #[test]
    fn replies_encode_by_tag() {
        let mut out = Vec::new();
        encode_reply(
            &mut out,
            Value::Array(vec![Value::Nil, Value::Int(-2), Value::Okay]),
        )
        .unwrap();
        let mut want = vec![4, 3, 0, 0, 0, 0, 1];
        want.extend_from_slice(&(-2i64).to_le_bytes());
        want.extend_from_slice(&[3, 2, 0, 0, 0, b'O', b'K']);
        assert_eq!(out, want);
    }

    fn nested(depth: usize) -> Value {
        (0..depth).fold(Value::Int(1), |inner, _| Value::Array(vec![inner]))
    }

    #[test]
    fn a_reply_nested_too_deeply_is_refused() {
        let mut out = Vec::new();
        assert_eq!(encode_reply(&mut out, nested(MAX_REPLY_DEPTH)), Ok(()));
        assert_eq!(
            encode_reply(&mut Vec::new(), nested(MAX_REPLY_DEPTH + 1)),
            Err(ReplyTooDeep)
        );
        let map = Value::Map(vec![(Value::Nil, nested(MAX_REPLY_DEPTH))]);
        assert_eq!(encode_reply(&mut Vec::new(), map), Err(ReplyTooDeep));
    }
}
