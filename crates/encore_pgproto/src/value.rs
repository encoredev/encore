//! Decoding of `Bind` parameter values into a human-readable form.
//!
//! Bind parameters arrive as raw bytes tagged with a per-parameter *format
//! code* (0 = text, 1 = binary). Text values are already printable; binary
//! values require knowing the parameter's type OID to decode. We decode the
//! common scalar types and otherwise retain the raw bytes with a hex preview —
//! full type coverage is intentionally out of scope for now.

use bytes::Bytes;
use postgres_protocol::Oid;
use postgres_protocol::types;

/// The text format code as it appears on the wire.
pub const FORMAT_TEXT: i16 = 0;
/// The binary format code as it appears on the wire.
pub const FORMAT_BINARY: i16 = 1;

// Stable built-in type OIDs (from PostgreSQL's `pg_type`).
mod oid {
    use postgres_protocol::Oid;
    pub const BOOL: Oid = 16;
    pub const BYTEA: Oid = 17;
    pub const CHAR: Oid = 18;
    pub const NAME: Oid = 19;
    pub const INT8: Oid = 20;
    pub const INT2: Oid = 21;
    pub const INT4: Oid = 23;
    pub const TEXT: Oid = 25;
    pub const OID: Oid = 26;
    pub const FLOAT4: Oid = 700;
    pub const FLOAT8: Oid = 701;
    pub const VARCHAR: Oid = 1043;
    pub const UUID: Oid = 2950;
}

/// A decoded `Bind` parameter value.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ParamValue {
    /// A SQL `NULL`.
    Null,
    /// A text-format value, decoded lossily as UTF-8.
    Text(String),
    /// A binary-format value.
    Binary {
        /// The parameter's type OID, if known (from `Parse`/`ParameterDescription`).
        oid: Option<Oid>,
        /// A best-effort decoding of the value, when the OID is a known scalar.
        decoded: Option<String>,
        /// The raw bytes as received.
        #[cfg_attr(feature = "serde", serde(with = "bytes_as_hex"))]
        raw: Bytes,
    },
}

impl ParamValue {
    /// Decode a single bound parameter.
    ///
    /// * `format` — the wire format code (`0` text, `1` binary).
    /// * `oid` — the parameter's type OID if known.
    /// * `raw` — the value bytes, or `None` for `NULL`.
    pub fn decode(format: i16, oid: Option<Oid>, raw: Option<Bytes>) -> ParamValue {
        let Some(raw) = raw else {
            return ParamValue::Null;
        };

        if format == FORMAT_TEXT {
            return ParamValue::Text(String::from_utf8_lossy(&raw).into_owned());
        }

        let decoded = oid.and_then(|oid| decode_binary(oid, &raw));
        ParamValue::Binary { oid, decoded, raw }
    }

    /// A short printable rendering of the value for display in a trace.
    pub fn display(&self) -> String {
        match self {
            ParamValue::Null => "NULL".to_string(),
            ParamValue::Text(s) => s.clone(),
            ParamValue::Binary { decoded, raw, .. } => {
                decoded.clone().unwrap_or_else(|| hex_preview(raw))
            }
        }
    }
}

/// Best-effort decode of a binary-format value given its type OID.
fn decode_binary(oid: Oid, buf: &[u8]) -> Option<String> {
    match oid {
        oid::BOOL => types::bool_from_sql(buf).ok().map(|v| v.to_string()),
        oid::INT2 => types::int2_from_sql(buf).ok().map(|v| v.to_string()),
        oid::INT4 => types::int4_from_sql(buf).ok().map(|v| v.to_string()),
        oid::INT8 => types::int8_from_sql(buf).ok().map(|v| v.to_string()),
        oid::OID => types::oid_from_sql(buf).ok().map(|v| v.to_string()),
        oid::FLOAT4 => types::float4_from_sql(buf).ok().map(|v| v.to_string()),
        oid::FLOAT8 => types::float8_from_sql(buf).ok().map(|v| v.to_string()),
        oid::CHAR => types::char_from_sql(buf).ok().map(|v| v.to_string()),
        oid::TEXT | oid::VARCHAR | oid::NAME | oid::BYTEA => {
            types::text_from_sql(buf).ok().map(|v| v.to_string())
        }
        oid::UUID => types::uuid_from_sql(buf).ok().map(format_uuid),
        _ => None,
    }
}

fn format_uuid(bytes: [u8; 16]) -> String {
    let mut s = String::with_capacity(36);
    for (i, b) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn hex_preview(bytes: &[u8]) -> String {
    const MAX: usize = 32;
    let mut s = String::from("\\x");
    for b in bytes.iter().take(MAX) {
        s.push_str(&format!("{b:02x}"));
    }
    if bytes.len() > MAX {
        s.push('…');
    }
    s
}

#[cfg(feature = "serde")]
mod bytes_as_hex {
    use bytes::Bytes;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &Bytes, s: S) -> Result<S::Ok, S::Error> {
        let mut hex = String::with_capacity(bytes.len() * 2);
        for b in bytes.iter() {
            hex.push_str(&format!("{b:02x}"));
        }
        s.serialize_str(&hex)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Bytes, D::Error> {
        let hex = String::deserialize(d)?;
        let mut out = Vec::with_capacity(hex.len() / 2);
        let bytes = hex.as_bytes();
        let mut i = 0;
        while i + 1 < bytes.len() {
            let hi = (bytes[i] as char).to_digit(16).unwrap_or(0);
            let lo = (bytes[i + 1] as char).to_digit(16).unwrap_or(0);
            out.push((hi * 16 + lo) as u8);
            i += 2;
        }
        Ok(Bytes::from(out))
    }
}
