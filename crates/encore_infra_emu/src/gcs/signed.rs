//! V4 signed URLs against the emulator: minting them for the dev dashboard,
//! and enforcing their expiry when one is used (port of the v1 daemon's
//! `validateGcsSignedRequest`).
//!
//! The emulator never verifies signatures; anyone who can reach it can read
//! its objects regardless. It only enforces the expiry a signed URL carries,
//! so a URL handed out as temporary stops working when it says it does.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, NaiveDateTime, Utc};
use percent_encoding::{AsciiSet, CONTROLS, NON_ALPHANUMERIC, utf8_percent_encode};

/// The `X-Goog-Date` format.
const DATE_LAYOUT: &str = "%Y%m%dT%H%M%SZ";

/// How far a signed URL's date may sit in the future, and how long past its
/// expiry it is still accepted, to allow for clock skew.
const GRACE: chrono::Duration = chrono::Duration::seconds(30);

/// Characters escaped in an object key used as a URL path, as the runtime's
/// `public_url` escapes them: `%` too, which in a key is data, not the start
/// of an escape.
const PATH: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// The URL an object is publicly served at: `<base>/<bucket>/<key>`, the shape
/// the runtime's `public_url` returns for a public bucket.
pub fn public_object_url(base_url: &str, bucket: &str, key: &str) -> String {
    format!(
        "{}/{}/{}",
        base_url.trim_end_matches('/'),
        utf8_percent_encode(bucket, PATH),
        utf8_percent_encode(key, PATH)
    )
}

/// A V4-style signed download URL for an object, valid from `now` for `ttl`.
///
/// The signature is a stand-in: the emulator only checks that it is present.
pub fn signed_url(
    base_url: &str,
    bucket: &str,
    key: &str,
    now: DateTime<Utc>,
    ttl: Duration,
) -> String {
    let date = now.format(DATE_LAYOUT).to_string();
    let credential = format!(
        "local@encore.dev/{}/auto/storage/goog4_request",
        now.format("%Y%m%d")
    );
    let query = [
        ("X-Goog-Algorithm", "GOOG4-RSA-SHA256".to_string()),
        ("X-Goog-Credential", credential),
        ("X-Goog-Date", date),
        ("X-Goog-Expires", ttl.as_secs().to_string()),
        ("X-Goog-SignedHeaders", "host".to_string()),
        ("X-Goog-Signature", "unverified".to_string()),
    ]
    .iter()
    .map(|(k, v)| format!("{k}={}", utf8_percent_encode(v, NON_ALPHANUMERIC)))
    .collect::<Vec<_>>()
    .join("&");
    format!("{}?{query}", public_object_url(base_url, bucket, key))
}

/// Whether a request's query carries a V4 signature, which makes it a signed
/// URL whose expiry must be checked.
pub(crate) fn is_signed(params: &HashMap<String, String>) -> bool {
    params
        .keys()
        .any(|k| k.eq_ignore_ascii_case("x-goog-signature"))
}

/// Checks a signed request's expiry, as the v1 daemon does. The signature is
/// only required to be present.
pub(crate) fn validate_signed_request(
    params: &HashMap<String, String>,
    now: DateTime<Utc>,
) -> Result<(), String> {
    let param = |name: &str| {
        params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("missing or empty query param {name:?}"))
    };
    param("x-goog-signature")?;
    param("x-goog-credential")?;

    let start = NaiveDateTime::parse_from_str(param("x-goog-date")?, DATE_LAYOUT)
        .map_err(|_| "failed to parse x-goog-date".to_string())?
        .and_utc();
    if start > now + GRACE {
        return Err("URL expiration base date is in the future".into());
    }
    let expires: i64 = param("x-goog-expires")?
        .parse()
        .map_err(|_| "failed to parse x-goog-expires value into an integer".to_string())?;
    // Any integer the request says: one past what a duration or a date can
    // hold is refused, not overflowed.
    let expiry = chrono::TimeDelta::try_seconds(expires)
        .and_then(|lifetime| start.checked_add_signed(lifetime))
        .ok_or_else(|| "x-goog-expires is out of range".to_string())?;
    if expiry < now - GRACE {
        return Err("URL is expired".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query_of(url: &str) -> HashMap<String, String> {
        let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .map(|(k, v)| {
                let v = percent_encoding::percent_decode_str(v).decode_utf8_lossy();
                (k.to_string(), v.into_owned())
            })
            .collect()
    }

    #[test]
    fn escapes_keys_like_the_runtime() {
        assert_eq!(
            public_object_url("http://127.0.0.1:1/", "b", "dir/a b#1.txt"),
            "http://127.0.0.1:1/b/dir/a%20b%231.txt"
        );
        assert_eq!(
            public_object_url("http://127.0.0.1:1", "b", "100%.txt"),
            "http://127.0.0.1:1/b/100%25.txt"
        );
    }

    #[test]
    fn signed_urls_are_valid_until_they_expire() {
        // X-Goog-Date has whole seconds, so mint at one to test the boundary exactly.
        let minted = DateTime::from_timestamp(Utc::now().timestamp() - 60, 0).unwrap();
        let url = signed_url("http://e", "b", "a.txt", minted, Duration::from_secs(900));
        assert!(url.starts_with("http://e/b/a.txt?X-Goog-Algorithm="));
        let params = query_of(&url);
        assert!(is_signed(&params));

        assert_eq!(validate_signed_request(&params, Utc::now()), Ok(()));
        // Within the grace period after expiry, then past it.
        let expiry = minted + chrono::Duration::seconds(900);
        assert_eq!(validate_signed_request(&params, expiry + GRACE), Ok(()));
        assert_eq!(
            validate_signed_request(&params, expiry + GRACE + chrono::Duration::seconds(1)),
            Err("URL is expired".into())
        );
        // Minted in the future, beyond the grace period.
        assert!(validate_signed_request(&params, minted - chrono::Duration::seconds(31)).is_err());
    }

    #[test]
    fn rejects_incomplete_signed_requests() {
        let url = signed_url(
            "http://e",
            "b",
            "a.txt",
            Utc::now(),
            Duration::from_secs(60),
        );
        let mut params = query_of(&url);
        params.remove("X-Goog-Credential");
        assert_eq!(
            validate_signed_request(&params, Utc::now()),
            Err("missing or empty query param \"x-goog-credential\"".into())
        );
        assert!(!is_signed(&HashMap::new()));
    }

    #[test]
    fn an_expiry_too_large_to_add_is_refused() {
        let url = signed_url(
            "http://e",
            "b",
            "a.txt",
            Utc::now(),
            Duration::from_secs(60),
        );
        let mut params = query_of(&url);
        for expires in [
            // More seconds than a duration holds.
            i64::MAX.to_string(),
            i64::MIN.to_string(),
            // A duration, but past the last date there is.
            (i64::MAX / 1000).to_string(),
        ] {
            params.insert("X-Goog-Expires".to_string(), expires.clone());
            assert_eq!(
                validate_signed_request(&params, Utc::now()),
                Err("x-goog-expires is out of range".into()),
                "{expires}"
            );
        }
    }
}
