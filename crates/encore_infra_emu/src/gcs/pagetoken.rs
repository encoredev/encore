//! List pagination tokens (port of `gcsutil/gcspagetoken`).
//!
//! Go encodes a protobuf `GcsPageToken{ last_file }` and base64s it. Page tokens
//! are **opaque to clients** (they round-trip the `nextPageToken` back as
//! `pageToken` verbatim), so we skip the protobuf and base64-encode the last
//! filename directly — same external behavior, no proto dependency. A listing
//! of versions goes on from a generation of a name, so its token adds the
//! generation after a line feed, which no object name holds.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use super::error::{Error, Result};

/// Returns a synthetic page token to find files greater than `greater_than`.
pub fn encode_page_token(greater_than: &str) -> String {
    STANDARD.encode(greater_than.as_bytes())
}

/// Returns a page token to find the versions after `generation` of the file
/// `name`.
pub fn encode_version_page_token(name: &str, generation: i64) -> String {
    encode_page_token(&format!("{name}\n{generation}"))
}

/// Decodes a page token back to the name of the last file returned, and the
/// generation of it for a token of a listing of versions.
pub fn decode_page_token(token: &str) -> Result<(String, Option<i64>)> {
    let invalid =
        |e: &dyn std::fmt::Display| Error::bad_request(format!("invalid pageToken {token}: {e}"));
    let bytes = STANDARD.decode(token.as_bytes()).map_err(|e| {
        Error::bad_request(format!("could not base64 decode pageToken {token}: {e}"))
    })?;
    let decoded = String::from_utf8(bytes).map_err(|e| invalid(&e))?;
    match decoded.rsplit_once('\n') {
        Some((name, generation)) => {
            let generation = generation.parse().map_err(|e| invalid(&e))?;
            Ok((name.to_string(), Some(generation)))
        }
        None => Ok((decoded, None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips() {
        let token = encode_page_token("foo/bar.txt");
        assert_ne!(token, "foo/bar.txt"); // encoded, not raw
        assert_eq!(
            decode_page_token(&token).unwrap(),
            ("foo/bar.txt".to_string(), None)
        );
        assert!(decode_page_token("not!base64!").is_err());

        let token = encode_version_page_token("foo/bar.txt", 42);
        assert_eq!(
            decode_page_token(&token).unwrap(),
            ("foo/bar.txt".to_string(), Some(42))
        );
    }
}
