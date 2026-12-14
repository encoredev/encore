//! Decoding `RowBinaryWithNamesAndTypes`: a header of column names and types,
//! then each row's values back to back, little-endian.

use std::net::{Ipv4Addr, Ipv6Addr};

use uuid::Uuid;

use crate::Error;
use crate::types::Type;
use crate::value::Value;

/// Not enough bytes yet: decode again once more have arrived.
#[derive(Debug)]
pub(crate) enum Short {
    Incomplete,
    Invalid(Error),
}

impl From<Error> for Short {
    fn from(e: Error) -> Self {
        Short::Invalid(e)
    }
}

type R<T> = Result<T, Short>;

// On a short read, each enclosing container saves its completed prefix
// and the byte offset of the next value. The outermost prefix is pushed
// last, so retrying the same row visits them in pop order.
#[derive(Default)]
pub(crate) struct PartialRow {
    prefixes: Vec<(usize, Prefix)>,
}

enum Prefix {
    Values(Vec<Value>),
    Map(Vec<(Value, Value)>, Option<Value>),
}

pub(crate) struct Reader<'a> {
    pub(crate) partial: PartialRow,
    buf: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        Self::resume(buf, PartialRow::default())
    }

    pub(crate) fn resume(buf: &'a [u8], partial: PartialRow) -> Self {
        Reader {
            buf,
            pos: 0,
            partial,
        }
    }

    fn take(&mut self, n: usize) -> R<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(Short::Incomplete)?;
        if end > self.buf.len() {
            return Err(Short::Incomplete);
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn arr<const N: usize>(&mut self) -> R<[u8; N]> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }

    fn u8(&mut self) -> R<u8> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn varint(&mut self) -> R<u64> {
        let mut x = 0u64;
        for i in 0..10 {
            let b = self.u8()?;
            x |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                return Ok(x);
            }
        }
        Err(Short::Invalid(Error::Decode("varint too long".into())))
    }

    fn len(&mut self) -> R<usize> {
        let n = self.varint()?;
        // A length longer than any response can carry is corrupt data (or
        // an exception's text being read as a row), not a short read.
        if n > (1 << 40) {
            return Err(Short::Invalid(Error::Decode(format!(
                "implausible length {n}"
            ))));
        }
        Ok(n as usize)
    }

    pub(crate) fn bytes(&mut self) -> R<&'a [u8]> {
        let n = self.len()?;
        self.take(n)
    }

    pub(crate) fn string(&mut self) -> R<String> {
        let b = self.bytes()?;
        String::from_utf8(b.to_vec())
            .map_err(|_| Short::Invalid(Error::Decode("header is not UTF-8".into())))
    }

    fn prefix(&mut self) -> Option<Prefix> {
        let (pos, prefix) = self.partial.prefixes.pop()?;
        self.pos = pos;
        Some(prefix)
    }

    /// Rows, arrays and tuples all encode their values consecutively.
    pub(crate) fn values<'t>(
        &mut self,
        types: impl ExactSizeIterator<Item = &'t Type>,
    ) -> R<Vec<Value>> {
        let mut values = match self.prefix() {
            None => Vec::with_capacity(types.len().min(4096)),
            Some(Prefix::Values(values)) => values,
            _ => unreachable!("expected a sequence prefix"),
        };
        for t in types.skip(values.len()) {
            let pos = self.pos;
            match self.value(t) {
                Ok(v) => values.push(v),
                Err(e) => {
                    self.partial.prefixes.push((pos, Prefix::Values(values)));
                    return Err(e);
                }
            }
        }
        Ok(values)
    }

    fn map(&mut self, k: &Type, val: &Type) -> R<Value> {
        let n = self.len()?;
        let (mut entries, mut key) = match self.prefix() {
            None => (Vec::with_capacity(n.min(4096)), None),
            Some(Prefix::Map(entries, key)) => (entries, key),
            _ => unreachable!("expected a map prefix"),
        };
        while entries.len() < n {
            let pos = self.pos;
            match self.value(if key.is_some() { val } else { k }) {
                Ok(v) => match key.take() {
                    None => key = Some(v),
                    Some(k) => entries.push((k, v)),
                },
                Err(e) => {
                    self.partial.prefixes.push((pos, Prefix::Map(entries, key)));
                    return Err(e);
                }
            }
        }
        Ok(Value::Map(entries))
    }

    pub(crate) fn value(&mut self, t: &Type) -> R<Value> {
        Ok(match t {
            Type::Bool => Value::Bool(self.u8()? != 0),
            Type::Int8 => Value::Int(i64::from(self.u8()? as i8)),
            Type::Int16 => Value::Int(i64::from(i16::from_le_bytes(self.arr()?))),
            Type::Int32 => Value::Int(i64::from(i32::from_le_bytes(self.arr()?))),
            Type::Int64 | Type::Interval => Value::Int(i64::from_le_bytes(self.arr()?)),
            Type::Int128 => Value::Int128(i128::from_le_bytes(self.arr()?)),
            Type::Int256 => Value::BigInt(int256_text(&self.arr::<32>()?, true)),
            Type::UInt8 => Value::UInt(u64::from(self.u8()?)),
            Type::UInt16 => Value::UInt(u64::from(u16::from_le_bytes(self.arr()?))),
            Type::UInt32 => Value::UInt(u64::from(u32::from_le_bytes(self.arr()?))),
            Type::UInt64 => Value::UInt(u64::from_le_bytes(self.arr()?)),
            Type::UInt128 => Value::UInt128(u128::from_le_bytes(self.arr()?)),
            Type::UInt256 => Value::BigInt(int256_text(&self.arr::<32>()?, false)),
            Type::Float32 => Value::Float32(f32::from_le_bytes(self.arr()?)),
            Type::Float64 => Value::Float64(f64::from_le_bytes(self.arr()?)),
            Type::BFloat16 => {
                let bits = u16::from_le_bytes(self.arr()?);
                Value::Float32(f32::from_bits(u32::from(bits) << 16))
            }
            Type::Decimal { precision, scale } => {
                let text = match precision {
                    0..=9 => decimal_text(
                        i128::from(i32::from_le_bytes(self.arr()?)).to_string(),
                        *scale,
                    ),
                    10..=18 => decimal_text(
                        i128::from(i64::from_le_bytes(self.arr()?)).to_string(),
                        *scale,
                    ),
                    19..=38 => decimal_text(i128::from_le_bytes(self.arr()?).to_string(), *scale),
                    _ => decimal_text(int256_text(&self.arr::<32>()?, true), *scale),
                };
                Value::Decimal(text)
            }
            Type::String | Type::Json => {
                let b = self.bytes()?;
                if matches!(t, Type::Json) {
                    Value::Json(String::from_utf8_lossy(b).into_owned())
                } else {
                    Value::String(b.to_vec())
                }
            }
            Type::FixedString(n) => Value::String(self.take(*n)?.to_vec()),
            Type::Uuid => {
                let hi = u64::from_le_bytes(self.arr()?);
                let lo = u64::from_le_bytes(self.arr()?);
                Value::Uuid(Uuid::from_u64_pair(hi, lo))
            }
            Type::Date => Value::Date(i32::from(u16::from_le_bytes(self.arr()?))),
            Type::Date32 => Value::Date(i32::from_le_bytes(self.arr()?)),
            Type::DateTime(tz) => Value::DateTime {
                secs: i64::from(u32::from_le_bytes(self.arr()?)),
                tz: tz.clone(),
            },
            Type::DateTime64(p, tz) => Value::DateTime64 {
                ticks: i64::from_le_bytes(self.arr()?),
                precision: *p,
                tz: tz.clone(),
            },
            Type::Time => Value::Time(i64::from(i32::from_le_bytes(self.arr()?))),
            Type::Time64(p) => Value::Time64 {
                ticks: i64::from_le_bytes(self.arr()?),
                precision: *p,
            },
            Type::Enum8(names) => {
                let v = self.u8()? as i8;
                Value::Enum(enum_name(names, v)?)
            }
            Type::Enum16(names) => {
                let v = i16::from_le_bytes(self.arr()?);
                Value::Enum(enum_name(names, v)?)
            }
            Type::Ipv4 => Value::Ipv4(Ipv4Addr::from(u32::from_le_bytes(self.arr()?))),
            Type::Ipv6 => Value::Ipv6(Ipv6Addr::from(self.arr::<16>()?)),
            Type::Nullable(inner) => {
                if self.u8()? != 0 {
                    Value::Null
                } else {
                    self.value(inner)?
                }
            }
            Type::Array(inner) => {
                let n = self.len()?;
                Value::Array(self.values(std::iter::repeat_n(inner.as_ref(), n))?)
            }
            Type::Tuple(elems) => Value::Tuple(self.values(elems.iter().map(|(_, t)| t))?),
            Type::Map(k, val) => self.map(k, val)?,
            Type::Variant(types) => {
                let d = self.u8()?;
                if d == 255 {
                    Value::Null
                } else {
                    let t = types.get(usize::from(d)).ok_or_else(|| {
                        Short::Invalid(Error::Decode(format!("variant discriminator {d}")))
                    })?;
                    self.value(t)?
                }
            }
            Type::Nothing => {
                // Only ever inside Nullable, which reads it as null; a bare
                // one has a placeholder byte.
                self.u8()?;
                Value::Null
            }
            Type::Unsupported(name) => {
                return Err(Short::Invalid(Error::Decode(format!(
                    "columns of type {name} can't be read: cast the column in the query \
                     (toString(c), or finalizeAggregation(c) for an aggregate state)"
                ))));
            }
        })
    }
}

fn enum_name<T: PartialEq + Copy + std::fmt::Display>(names: &[(String, T)], v: T) -> R<String> {
    names
        .iter()
        .find(|(_, n)| *n == v)
        .map(|(s, _)| s.clone())
        .ok_or_else(|| Short::Invalid(Error::Decode(format!("unknown enum value {v}"))))
}

/// Places a decimal point `scale` digits from the right of an integer's text.
fn decimal_text(int: String, scale: u8) -> String {
    if scale == 0 {
        return int;
    }
    let (sign, digits) = match int.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", int.as_str()),
    };
    let scale = usize::from(scale);
    let padded = if digits.len() <= scale {
        format!("{}{digits}", "0".repeat(scale - digits.len() + 1))
    } else {
        digits.to_string()
    };
    let (i, f) = padded.split_at(padded.len() - scale);
    format!("{sign}{i}.{f}")
}

/// The decimal text of a 256-bit little-endian two's-complement integer.
fn int256_text(le: &[u8; 32], signed: bool) -> String {
    let mut limbs = [0u64; 4];
    for (i, l) in limbs.iter_mut().enumerate() {
        *l = u64::from_le_bytes(le[i * 8..i * 8 + 8].try_into().unwrap());
    }
    let negative = signed && (limbs[3] >> 63) == 1;
    if negative {
        // Two's complement: invert and add one.
        let mut carry = 1u128;
        for l in limbs.iter_mut() {
            let v = u128::from(!*l) + carry;
            *l = v as u64;
            carry = v >> 64;
        }
    }
    let mut digits = Vec::new();
    while limbs.iter().any(|&l| l != 0) {
        // Divide by 10^19, most significant limb first.
        let mut rem = 0u128;
        for l in limbs.iter_mut().rev() {
            let cur = (rem << 64) | u128::from(*l);
            *l = (cur / 10_000_000_000_000_000_000) as u64;
            rem = cur % 10_000_000_000_000_000_000;
        }
        digits.push(rem as u64);
    }
    let mut s = String::new();
    if negative {
        s.push('-');
    }
    match digits.split_last() {
        None => s.push('0'),
        Some((first, rest)) => {
            s.push_str(&first.to_string());
            for d in rest.iter().rev() {
                s.push_str(&format!("{d:019}"));
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimals() {
        assert_eq!(decimal_text("1230".into(), 2), "12.30");
        assert_eq!(decimal_text("-5".into(), 3), "-0.005");
        assert_eq!(decimal_text("7".into(), 0), "7");
    }

    #[test]
    fn int256() {
        let mut b = [0u8; 32];
        assert_eq!(int256_text(&b, true), "0");
        b[0] = 42;
        assert_eq!(int256_text(&b, true), "42");
        let all = [0xffu8; 32];
        assert_eq!(int256_text(&all, true), "-1");
        assert_eq!(
            int256_text(&all, false),
            "115792089237316195423570985008687907853269984665640564039457584007913129639935"
        );
    }

    #[test]
    fn resumes_nested_values_one_byte_at_a_time() {
        let types = [
            Type::String,
            Type::parse("Array(Tuple(UInt8, Map(String, Array(Nullable(UInt16)))))").unwrap(),
            Type::UInt16,
        ];
        let mut bytes = vec![0x80, 1]; // A two-byte string length.
        bytes.extend([b'x'; 128]);
        bytes.extend([
            2, // Two tuples
            7, 2, // First tuple, two map entries
            2, b'a', b'b', 3, 0, 1, 0, 1, 0, 2, 0, // "ab" -> [1, NULL, 2]
            1, b'c', 0, // "c" -> []
            8, 0, // Second tuple, empty map
            9, 0, // Last column
        ]);
        let expected = Reader::new(&bytes).values(types.iter()).unwrap();
        let mut partial = PartialRow::default();
        for end in 1..bytes.len() {
            let mut r = Reader::resume(&bytes[..end], partial);
            assert!(matches!(r.values(types.iter()), Err(Short::Incomplete)));
            partial = r.partial;
        }
        // Only the last UInt16 is still incomplete. The string and the
        // nested array must be retained, ready to skip on the next read.
        assert!(matches!(
            partial.prefixes.as_slice(),
            [(pos, Prefix::Values(values))] if *pos == bytes.len() - 2 && values == &expected[..2]
        ));
        let mut r = Reader::resume(&bytes, partial);
        assert_eq!(r.values(types.iter()).unwrap(), expected);
        assert_eq!(r.pos, bytes.len());
        assert!(r.partial.prefixes.is_empty());
    }

    #[test]
    fn values() {
        let t = Type::parse("Tuple(Nullable(String), Array(UInt16), Map(String, Int8))").unwrap();
        let bytes = [
            0u8, 2, b'h', b'i', // Some("hi")
            2, 1, 0, 2, 0, // [1, 2]
            1, 1, b'k', 0xff, // {"k": -1}
        ];
        let mut r = Reader::new(&bytes);
        assert_eq!(
            r.value(&t).unwrap(),
            Value::Tuple(vec![
                Value::String(b"hi".to_vec()),
                Value::Array(vec![Value::UInt(1), Value::UInt(2)]),
                Value::Map(vec![(Value::String(b"k".to_vec()), Value::Int(-1))]),
            ])
        );
        let mut short = Reader::new(&bytes[..5]);
        assert!(matches!(short.value(&t), Err(Short::Incomplete)));
    }
}
