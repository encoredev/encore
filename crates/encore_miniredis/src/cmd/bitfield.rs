//! BITFIELD and BITFIELD_RO: integers of any width up to 64 bits, read and
//! written at any bit offset of a string.

use std::sync::Arc;

use super::parse_int;
use crate::connection::ConnCtx;
use crate::db::SharedState;
use crate::dispatch::{CommandTable, MSG_INVALID_INT, MSG_SYNTAX_ERROR, MSG_WRONG_TYPE};
use crate::frame::Frame;
use crate::types::KeyType;

pub fn register(table: &mut CommandTable) {
    table.add("BITFIELD", cmd_bitfield);
    table.add("BITFIELD_RO", cmd_bitfield_ro);
}

const MSG_INVALID_TYPE: &str = "ERR Invalid bitfield type. Use something like i16 u8. Note that u64 is not supported but i64 is.";
const MSG_INVALID_OFFSET: &str = "ERR bit offset is not an integer or out of range";
const MSG_INVALID_OVERFLOW: &str = "ERR Invalid OVERFLOW type specified";
const MSG_RO_GET_ONLY: &str = "ERR BITFIELD_RO only supports the GET subcommand";

/// An integer type: `i5`, `u8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Encoding {
    signed: bool,
    bits: u32,
}

impl Encoding {
    fn parse(arg: &[u8]) -> Option<Encoding> {
        let (signed, bits) = match arg.split_first()? {
            (b'i' | b'I', bits) => (true, bits),
            (b'u' | b'U', bits) => (false, bits),
            _ => return None,
        };
        let bits: u32 = std::str::from_utf8(bits).ok()?.parse().ok()?;
        // u64 is not supported: its values don't all fit the reply's i64.
        let max = if signed { 64 } else { 63 };
        (1..=max)
            .contains(&bits)
            .then_some(Encoding { signed, bits })
    }

    fn min(self) -> i128 {
        if self.signed {
            -(1i128 << (self.bits - 1))
        } else {
            0
        }
    }

    fn max(self) -> i128 {
        if self.signed {
            (1i128 << (self.bits - 1)) - 1
        } else {
            (1i128 << self.bits) - 1
        }
    }

    /// `value` brought into range as `overflow` says, or `None` if it fails.
    fn fit(self, value: i128, overflow: Overflow) -> Option<i64> {
        let (min, max) = (self.min(), self.max());
        if (min..=max).contains(&value) {
            return Some(value as i64);
        }
        match overflow {
            Overflow::Fail => None,
            Overflow::Sat => Some(value.clamp(min, max) as i64),
            Overflow::Wrap => {
                let span = 1i128 << self.bits;
                Some(((value - min).rem_euclid(span) + min) as i64)
            }
        }
    }

    /// The value of the raw bits `raw`, sign-extended if signed.
    fn decode(self, raw: u64) -> i64 {
        if self.signed && self.bits < 64 && raw & (1 << (self.bits - 1)) != 0 {
            (raw as i64) - (1i64 << self.bits)
        } else {
            raw as i64
        }
    }

    /// The raw bits of `value`, which is in range.
    fn encode(self, value: i64) -> u64 {
        if self.bits == 64 {
            value as u64
        } else {
            (value as u64) & ((1u64 << self.bits) - 1)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Overflow {
    Wrap,
    Sat,
    Fail,
}

#[derive(Debug)]
enum Op {
    Get(Encoding, u64),
    Set(Encoding, u64, i64, Overflow),
    IncrBy(Encoding, u64, i64, Overflow),
}

/// An offset: a bit, or with `#`, a multiple of the type's width.
fn parse_offset(arg: &[u8], encoding: Encoding) -> Option<u64> {
    let (multiple, digits) = match arg.strip_prefix(b"#") {
        Some(digits) => (true, digits),
        None => (false, arg),
    };
    let n: u64 = std::str::from_utf8(digits).ok()?.parse().ok()?;
    let offset = if multiple {
        n.checked_mul(encoding.bits as u64)?
    } else {
        n
    };
    // Redis's limit: a string of at most 512 MB.
    (offset.checked_add(encoding.bits as u64)? <= 512 * 1024 * 1024 * 8).then_some(offset)
}

fn parse_ops(args: &[Vec<u8>], read_only: bool) -> Result<Vec<Op>, Frame> {
    let mut ops = Vec::new();
    let mut overflow = Overflow::Wrap;
    let mut i = 0;
    while i < args.len() {
        let word = String::from_utf8_lossy(&args[i]).to_uppercase();
        let take = |n: usize| -> Result<&[Vec<u8>], Frame> {
            args.get(i + 1..i + 1 + n)
                .ok_or_else(|| Frame::error(MSG_SYNTAX_ERROR))
        };
        match word.as_str() {
            "GET" => {
                let a = take(2)?;
                let enc = Encoding::parse(&a[0]).ok_or_else(|| Frame::error(MSG_INVALID_TYPE))?;
                let off =
                    parse_offset(&a[1], enc).ok_or_else(|| Frame::error(MSG_INVALID_OFFSET))?;
                ops.push(Op::Get(enc, off));
                i += 3;
            }
            "SET" | "INCRBY" if read_only => return Err(Frame::error(MSG_RO_GET_ONLY)),
            "OVERFLOW" if read_only => return Err(Frame::error(MSG_RO_GET_ONLY)),
            "SET" | "INCRBY" => {
                let a = take(3)?;
                let enc = Encoding::parse(&a[0]).ok_or_else(|| Frame::error(MSG_INVALID_TYPE))?;
                let off =
                    parse_offset(&a[1], enc).ok_or_else(|| Frame::error(MSG_INVALID_OFFSET))?;
                let value = parse_int(&a[2]).ok_or_else(|| Frame::error(MSG_INVALID_INT))?;
                ops.push(match word.as_str() {
                    "SET" => Op::Set(enc, off, value, overflow),
                    _ => Op::IncrBy(enc, off, value, overflow),
                });
                i += 4;
            }
            "OVERFLOW" => {
                let a = take(1)?;
                overflow = match String::from_utf8_lossy(&a[0]).to_uppercase().as_str() {
                    "WRAP" => Overflow::Wrap,
                    "SAT" => Overflow::Sat,
                    "FAIL" => Overflow::Fail,
                    _ => return Err(Frame::error(MSG_INVALID_OVERFLOW)),
                };
                i += 2;
            }
            _ if read_only => return Err(Frame::error(MSG_RO_GET_ONLY)),
            _ => return Err(Frame::error(MSG_SYNTAX_ERROR)),
        }
    }
    Ok(ops)
}

fn get_bits(buf: &[u8], offset: u64, bits: u32) -> u64 {
    let mut value = 0u64;
    for i in 0..bits as u64 {
        let bit = offset + i;
        let byte = buf.get((bit / 8) as usize).copied().unwrap_or(0);
        value = (value << 1) | ((byte >> (7 - bit % 8)) & 1) as u64;
    }
    value
}

fn set_bits(buf: &mut Vec<u8>, offset: u64, bits: u32, value: u64) {
    let end = ((offset + bits as u64).div_ceil(8)) as usize;
    if buf.len() < end {
        buf.resize(end, 0);
    }
    for i in 0..bits as u64 {
        let bit = offset + i;
        let mask = 1u8 << (7 - bit % 8);
        let byte = &mut buf[(bit / 8) as usize];
        if (value >> (bits as u64 - 1 - i)) & 1 == 1 {
            *byte |= mask;
        } else {
            *byte &= !mask;
        }
    }
}

/// BITFIELD key [GET encoding offset | [OVERFLOW WRAP|SAT|FAIL]
/// SET encoding offset value | INCRBY encoding offset increment ...]
fn cmd_bitfield(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    bitfield(state, ctx, args, false)
}

/// BITFIELD_RO key [GET encoding offset ...]
fn cmd_bitfield_ro(state: &Arc<SharedState>, ctx: &mut ConnCtx, args: &[Vec<u8>]) -> Frame {
    bitfield(state, ctx, args, true)
}

fn bitfield(
    state: &Arc<SharedState>,
    ctx: &mut ConnCtx,
    args: &[Vec<u8>],
    read_only: bool,
) -> Frame {
    let key = String::from_utf8_lossy(&args[0]).into_owned();
    let ops = match parse_ops(&args[1..], read_only) {
        Ok(ops) => ops,
        Err(err) => return err,
    };

    let mut inner = state.lock();
    let now = inner.effective_now();
    let db = inner.db_mut(ctx.selected_db);
    if let Some(t) = db.key_type(&key)
        && t != KeyType::String
    {
        return Frame::error(MSG_WRONG_TYPE);
    }

    let mut buf = db.string_get(&key).cloned().unwrap_or_default();
    let mut written = false;
    let mut replies = Vec::with_capacity(ops.len());
    for op in ops {
        let reply = match op {
            Op::Get(enc, off) => Some(enc.decode(get_bits(&buf, off, enc.bits))),
            Op::Set(enc, off, value, overflow) => {
                let old = enc.decode(get_bits(&buf, off, enc.bits));
                enc.fit(value as i128, overflow).map(|new| {
                    set_bits(&mut buf, off, enc.bits, enc.encode(new));
                    written = true;
                    old
                })
            }
            Op::IncrBy(enc, off, incr, overflow) => {
                let old = enc.decode(get_bits(&buf, off, enc.bits));
                enc.fit(old as i128 + incr as i128, overflow)
                    .inspect(|&new| {
                        set_bits(&mut buf, off, enc.bits, enc.encode(new));
                        written = true;
                    })
            }
        };
        replies.push(match reply {
            Some(n) => Frame::Integer(n),
            None => Frame::Null,
        });
    }
    if written {
        db.string_set(&key, buf, now);
    }
    Frame::Array(replies)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_wrap_saturate_or_fail() {
        let u8 = Encoding::parse(b"u8").unwrap();
        assert_eq!(u8.fit(256, Overflow::Wrap), Some(0));
        assert_eq!(u8.fit(-1, Overflow::Wrap), Some(255));
        assert_eq!(u8.fit(300, Overflow::Sat), Some(255));
        assert_eq!(u8.fit(300, Overflow::Fail), None);
        let i8 = Encoding::parse(b"i8").unwrap();
        assert_eq!(i8.fit(128, Overflow::Wrap), Some(-128));
        assert_eq!(i8.fit(-129, Overflow::Sat), Some(-128));
        let i64 = Encoding::parse(b"i64").unwrap();
        assert_eq!(
            i64.fit(i64::MAX as i128 + 1, Overflow::Wrap),
            Some(i64::MIN)
        );
        assert!(Encoding::parse(b"u64").is_none());
        assert!(Encoding::parse(b"i0").is_none());
    }

    #[test]
    fn bits_are_read_most_significant_first() {
        let mut buf = Vec::new();
        set_bits(&mut buf, 4, 8, 0xAB);
        assert_eq!(buf, [0x0A, 0xB0]);
        assert_eq!(get_bits(&buf, 4, 8), 0xAB);
        let i4 = Encoding::parse(b"i4").unwrap();
        assert_eq!(i4.decode(get_bits(&buf, 4, 4)), -6);
        assert_eq!(parse_offset(b"#2", i4), Some(8));
    }

    #[test]
    fn offsets_past_the_string_limit_are_refused() {
        let u8 = Encoding::parse(b"u8").unwrap();
        let max = 512 * 1024 * 1024 * 8 - 8;
        assert_eq!(parse_offset(max.to_string().as_bytes(), u8), Some(max));
        assert_eq!(parse_offset((max + 1).to_string().as_bytes(), u8), None);
        assert_eq!(parse_offset(u64::MAX.to_string().as_bytes(), u8), None);
        assert_eq!(parse_offset(format!("#{}", u64::MAX).as_bytes(), u8), None);
    }
}
