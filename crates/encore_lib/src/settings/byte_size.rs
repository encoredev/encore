//! Sizes in bytes, as settings spell them: an integer, or a string with a
//! `KiB`, `MiB` or `GiB` suffix (`"64MiB"`, `"1 GiB"`).

use serde::Deserialize;

/// A size in bytes: an integer or a string with a `KiB`/`MiB`/`GiB` suffix.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub(crate) enum ByteSize {
    Bytes(u64),
    Text(String),
}

/// A size that is neither a number of bytes nor one with a known suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InvalidByteSize {
    pub value: String,
}

impl ByteSize {
    pub(crate) fn bytes(&self) -> Result<u64, InvalidByteSize> {
        let text = match self {
            ByteSize::Bytes(n) => return Ok(*n),
            ByteSize::Text(s) => s.trim(),
        };
        let bad = || InvalidByteSize {
            value: text.to_string(),
        };
        let (digits, unit) = text
            .find(|c: char| !c.is_ascii_digit())
            .map_or((text, ""), |i| text.split_at(i));
        let n: u64 = digits.parse().map_err(|_| bad())?;
        let mul: u64 = match unit.trim() {
            "" => 1,
            "KiB" => 1 << 10,
            "MiB" => 1 << 20,
            "GiB" => 1 << 30,
            _ => return Err(bad()),
        };
        n.checked_mul(mul).ok_or_else(bad)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(text: &str) -> Result<u64, InvalidByteSize> {
        ByteSize::Text(text.to_string()).bytes()
    }

    #[test]
    fn sizes_take_a_binary_suffix_or_none() {
        assert_eq!(ByteSize::Bytes(1024).bytes(), Ok(1024));
        assert_eq!(bytes("1024"), Ok(1024));
        assert_eq!(bytes("512KiB"), Ok(512 << 10));
        assert_eq!(bytes(" 64 MiB "), Ok(64 << 20));
        assert_eq!(bytes("1GiB"), Ok(1 << 30));
    }

    #[test]
    fn anything_else_is_invalid() {
        for text in ["1TB", "1GB", "MiB", "-1", "1.5GiB", "99999999999GiB"] {
            assert!(bytes(text).is_err(), "{text}");
        }
    }
}
