//! A message body as SNS carries it.
//!
//! SNS takes a message as a non-empty string, and SQS delivers it inside
//! SNS's JSON envelope, so a body is sent as it is only when it is text both
//! take. Anything else (a `[]byte`, `bytes` or protobuf topic's body, say) is
//! sent base64-encoded, and the [`ATTR_BODY_ENCODING`] attribute says so.
//! The subscriber decodes by that attribute alone, never by what the body
//! looks like, so a text body that happens to be valid base64 is delivered
//! as it is. A message without the attribute, from a publisher before it,
//! was sent as it is.

use std::collections::HashMap;

use anyhow::{Context, Result};
use base64::Engine;

/// The message attribute saying how a body was encoded for SNS. The
/// subscriber removes it, so a handler sees the attributes it was published
/// with.
pub(super) const ATTR_BODY_ENCODING: &str = "encore_body_encoding";

/// The body is base64-encoded.
const BASE64: &str = "base64";

/// The body is empty, which SNS does not take: the message carries
/// [`EMPTY_PLACEHOLDER`] in its place.
const EMPTY: &str = "empty";
const EMPTY_PLACEHOLDER: &str = "-";

/// Whether SNS and SQS take `c` as it is: XML's characters, which leaves out
/// the control characters but tab, newline and carriage return. A JSON body
/// has none of the others (they are escaped inside its strings), so it is
/// always sent as it is.
fn carried(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{FFFD}' | '\u{10000}'..)
}

/// Whether `body` is sent as it is.
fn sent_as_is(body: &[u8]) -> bool {
    !body.is_empty() && std::str::from_utf8(body).is_ok_and(|text| text.chars().all(carried))
}

/// The message SNS is sent for `body`, and the encoding attribute it needs,
/// if any.
pub(super) fn encode(body: Vec<u8>) -> (String, Option<&'static str>) {
    if body.is_empty() {
        (EMPTY_PLACEHOLDER.to_string(), Some(EMPTY))
    } else if sent_as_is(&body) {
        (String::from_utf8(body).expect("checked"), None)
    } else {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&body);
        (encoded, Some(BASE64))
    }
}

/// The bytes `body` encodes as published, taking the encoding attribute out
/// of `attrs`.
pub(super) fn decode(body: String, attrs: &mut HashMap<String, String>) -> Result<Vec<u8>> {
    match attrs.remove(ATTR_BODY_ENCODING).as_deref() {
        None => Ok(body.into_bytes()),
        Some(BASE64) => base64::engine::general_purpose::STANDARD
            .decode(body)
            .context("the message body is not the base64 its encoding attribute says"),
        Some(EMPTY) => Ok(Vec::new()),
        Some(other) => anyhow::bail!(
            "the message body's encoding {other:?} is not one this SDK knows; \
             it was published by a newer one"
        ),
    }
}

/// The bytes SNS counts for `body` as it is sent: the message and its
/// encoding attribute, name, value and data type, if it has one. Base64
/// takes 4 bytes for every 3.
pub(super) fn encoded_size(body: &[u8]) -> usize {
    let attr = |value: &str| ATTR_BODY_ENCODING.len() + value.len() + "String".len();
    if body.is_empty() {
        EMPTY_PLACEHOLDER.len() + attr(EMPTY)
    } else if sent_as_is(body) {
        body.len()
    } else {
        body.len().div_ceil(3) * 4 + attr(BASE64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(body: &[u8]) -> (String, Option<&'static str>, Vec<u8>) {
        let (message, encoding) = encode(body.to_vec());
        let mut attrs = HashMap::from([("source".to_string(), "web".to_string())]);
        if let Some(encoding) = encoding {
            attrs.insert(ATTR_BODY_ENCODING.to_string(), encoding.to_string());
        }
        let decoded = decode(message.clone(), &mut attrs).unwrap();
        assert_eq!(
            attrs,
            HashMap::from([("source".to_string(), "web".to_string())]),
            "the encoding attribute is taken out"
        );
        (message, encoding, decoded)
    }

    #[test]
    fn json_and_text_are_sent_as_they_are() {
        for body in [
            &br#"{"user":"ada","n":1}"#[..],
            br#"{"s":"line\nbreak\u0000"}"#,
            b"plain text\twith tabs\r\n",
            "unicode: \u{e9}\u{1F600}".as_bytes(),
        ] {
            let (message, encoding, decoded) = round_trip(body);
            assert_eq!(encoding, None, "{message}");
            assert_eq!(message.as_bytes(), body);
            assert_eq!(decoded, body);
            assert_eq!(encoded_size(body), body.len());
        }
    }

    #[test]
    fn bytes_that_are_not_text_are_sent_as_base64() {
        for body in [
            &[0xff, 0xfe, 0x00, 0x01][..],
            // Protobuf: field 1, varint 150.
            &[0x08, 0x96, 0x01],
            // Valid UTF-8 with a control character SNS does not take.
            b"a\x00b",
            b"\x08\x01",
            "\u{FFFF}".as_bytes(),
        ] {
            let (message, encoding, decoded) = round_trip(body);
            assert_eq!(encoding, Some(BASE64), "{body:?}");
            assert_eq!(decoded, body);
            assert_eq!(
                encoded_size(body),
                message.len() + ATTR_BODY_ENCODING.len() + BASE64.len() + "String".len()
            );
        }
    }

    #[test]
    fn an_empty_body_is_sent_as_a_placeholder() {
        let (message, encoding, decoded) = round_trip(b"");
        assert_eq!(encoding, Some(EMPTY));
        assert!(!message.is_empty(), "SNS does not take an empty message");
        assert!(decoded.is_empty());
    }

    #[test]
    fn a_body_is_decoded_by_its_attribute_alone() {
        // Valid base64, published as text: delivered as it is.
        let (message, encoding, decoded) = round_trip(b"aGVsbG8=");
        assert_eq!((message.as_str(), encoding), ("aGVsbG8=", None));
        assert_eq!(decoded, b"aGVsbG8=");
    }

    #[test]
    fn an_unknown_encoding_is_refused() {
        let mut attrs = HashMap::from([(ATTR_BODY_ENCODING.to_string(), "zstd".to_string())]);
        let err = decode("x".to_string(), &mut attrs).unwrap_err();
        assert!(err.to_string().contains("zstd"), "{err}");
    }

    #[test]
    fn a_bad_base64_body_is_refused() {
        let mut attrs = HashMap::from([(ATTR_BODY_ENCODING.to_string(), BASE64.to_string())]);
        assert!(decode("not base64!".to_string(), &mut attrs).is_err());
    }
}
