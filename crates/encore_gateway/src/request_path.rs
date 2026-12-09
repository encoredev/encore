//! A public request's path, as a gateway validates, normalizes, routes,
//! matches Middleware on, and sends it on (ADR 0009).
//!
//! The services behind a gateway percent-decode a path before they route it,
//! each its own way. Go's `ServeMux` decodes each segment, keeping an encoded
//! slash inside it. Python's ASGI and WSGI servers decode the whole path, so
//! an encoded slash becomes a separator there. Some middleware (such as chi's
//! `CleanPath`) collapses consecutive slashes (`//`) in place. A gateway that
//! matched on the raw path would read `secure%2Fdata` as one segment where
//! Python reads two, and `%73ecure` where Go and Python read `secure`: a
//! request could match a route while missing the Middleware guarding the path
//! its service serves, or reach a route no expose rule names.
//!
//! So a gateway [`prepare`]s a public request's path first according to its
//! [`PathPolicy`]:
//!
//! - Always refused with 400 `invalid_argument`: a raw or encoded backslash
//!   (`\`, `%5C`), a control character (`%00`–`%1F`, `%7F`, or raw), a `%` not
//!   followed by two hex digits, invalid UTF-8, a `.` or `..` segment (raw or
//!   encoded), and a percent-encoded RFC 3986 unreserved character (`%73ecure`).
//! - Configurable per gateway (`paths` in `encore.gateway.json`):
//!   - `encoded_slashes` (`%2F`, `%2f`): `reject` (default) or `normalize`
//!     (decode to `/` before dot-segment checks, duplicate-slash handling,
//!     routing, Middleware, and forwarding).
//!   - `duplicate_slashes` (`//`): `reject` (default) or `normalize` (merge
//!     consecutive slashes into `/` before routing, Middleware, and forwarding).
//!
//! Routes and Middleware then match the prepared path with its segments
//! [`decoded`], as the services read them, and the prepared path is sent on
//! without re-encoding remaining escapes (`%20`, `%3A`, `%C3%A9`).

use std::borrow::Cow;

use encore_runtimecfg::pb;

/// How a gateway handles a non-canonical path construct (ADR 0009).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PathAction {
    /// Refuse the request with 400 `invalid_argument`.
    #[default]
    Reject,
    /// Rewrite to the canonical form before routing, Middleware, and forwarding.
    Normalize,
}

/// How a gateway handles public request paths (ADR 0009).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PathPolicy {
    /// How `%2F` / `%2f` is handled. Defaults to [`PathAction::Reject`].
    pub encoded_slashes: PathAction,
    /// How consecutive slashes (`//`) are handled. Defaults to [`PathAction::Reject`].
    pub duplicate_slashes: PathAction,
}

impl PathPolicy {
    /// Reads the runtime config's `Gateway.Paths`, defaulting absent or
    /// unspecified fields to [`PathAction::Reject`].
    pub fn from_proto(paths: Option<&pb::gateway::Paths>) -> Self {
        let Some(paths) = paths else {
            return Self::default();
        };
        let action = |a: pb::gateway::paths::Action| match a {
            pb::gateway::paths::Action::Normalize => PathAction::Normalize,
            pb::gateway::paths::Action::Unspecified | pb::gateway::paths::Action::Reject => {
                PathAction::Reject
            }
        };
        Self {
            encoded_slashes: action(paths.encoded_slashes()),
            duplicate_slashes: action(paths.duplicate_slashes()),
        }
    }
}

/// Validates and (when configured) normalizes a public request's `path` under
/// `policy`. Returns `Cow::Borrowed(path)` when the path is accepted untouched,
/// `Cow::Owned` when `policy` rewrote `%2F` or `//`, or an error message for a
/// 400 `invalid_argument` refusal.
pub fn prepare<'a>(path: &'a str, policy: PathPolicy) -> Result<Cow<'a, str>, &'static str> {
    let bytes = path.as_bytes();
    let mut has_encoded_slash = false;
    let mut has_encoded_unreserved = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\\' => return Err("the path contains a backslash"),
            0x00..=0x1F | 0x7F => return Err("the path contains a control character"),
            b'%' => match (hex(bytes.get(i + 1)), hex(bytes.get(i + 2))) {
                (Some(hi), Some(lo)) => {
                    let byte = (hi << 4) | lo;
                    match byte {
                        b'\\' => return Err("the path contains an encoded backslash"),
                        0x00..=0x1F | 0x7F => return Err("the path contains a control character"),
                        b'/' => match policy.encoded_slashes {
                            PathAction::Reject => {
                                return Err("the path contains an encoded slash");
                            }
                            PathAction::Normalize => has_encoded_slash = true,
                        },
                        b if is_unreserved(b) => has_encoded_unreserved = true,
                        _ => {}
                    }
                    i += 3;
                }
                _ => {
                    return Err("the path contains a '%' that is not followed by two hex digits");
                }
            },
            _ => i += 1,
        }
    }

    // Decode `%2F` / `%2f` to `/` before checking dot segments or duplicate
    // slashes, so `/a/..%2Fb` and `/a%2F%2Fb` cannot slip past either check.
    let mut work: Cow<'a, str> = if has_encoded_slash {
        Cow::Owned(decode_slashes(path))
    } else {
        Cow::Borrowed(path)
    };

    // Validate UTF-8 of the single-pass percent-decoded path, and check dot
    // segments on that decoded form so `/a/%2E%2E/b` is rejected as a dot
    // segment too.
    let decoded_owned;
    let decoded_str: &str = if work.contains('%') {
        decoded_owned = decode_utf8(&work).ok_or("the path contains invalid UTF-8")?;
        &decoded_owned
    } else {
        &work
    };
    if decoded_str.split('/').any(|seg| seg == "." || seg == "..") {
        return Err("the path contains a '.' or '..' segment");
    }
    if has_encoded_unreserved {
        return Err("the path contains a percent-encoded unreserved character");
    }

    if work.contains("//") {
        match policy.duplicate_slashes {
            PathAction::Reject => return Err("the path contains consecutive slashes"),
            PathAction::Normalize => work = Cow::Owned(merge_slashes(&work)),
        }
    }

    Ok(work)
}

/// Validates `path` under the default strict [`PathPolicy`] (`reject` for both
/// encoded and duplicate slashes).
pub fn check(path: &str) -> Result<(), &'static str> {
    prepare(path, PathPolicy::default()).map(|_| ())
}

/// `path`, as it is sent on, with each segment percent-decoded: what its
/// routes and Middleware match. An encoded slash is left encoded, so the
/// segments stay where they were sent; a [`prepare`]d path has none.
/// Decoded bytes that are not UTF-8 are replaced, as Python's server
/// replaces them.
pub fn decoded(path: &str) -> Cow<'_, str> {
    if !path.contains('%') {
        return Cow::Borrowed(path);
    }
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
            && hi << 4 | lo != b'/'
        {
            out.push(hi << 4 | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// Replaces every `%2F` / `%2f` in `path` with `/`, advancing past complete
/// `%XX` escapes so `%252F` is left untouched.
fn decode_slashes(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = String::with_capacity(path.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            if (hi << 4) | lo == b'/' {
                out.push('/');
            } else {
                out.push_str(&path[i..i + 3]);
            }
            i += 3;
            continue;
        }
        let ch = path[i..].chars().next().expect("valid UTF-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Percent-decodes `path` once, returning `None` if the decoded bytes are not
/// valid UTF-8. Caller has already verified every `%` has two hex digits and
/// no `%2F` remains.
fn decode_utf8(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// Collapses runs of `/` into a single `/`.
fn merge_slashes(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut prev_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push('/');
                prev_slash = true;
            }
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    out
}

/// RFC 3986 Section 2.3 unreserved characters: `ALPHA / DIGIT / "-" / "." / "_" / "~"`.
fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')
}

fn hex(b: Option<&u8>) -> Option<u8> {
    b.and_then(|&b| (b as char).to_digit(16)).map(|d| d as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_policy_refuses_ambiguous_and_non_canonical_paths() {
        for path in [
            "/py/site/secure%2Fdata",
            "/py/site/secure%2fdata",
            "/py/items/1%2Finternal",
            "/a%5Cb",
            "/a%5cb",
            "/a\\b",
            "/a/../b",
            "/a/./b",
            "/a/%2E%2E/b",
            "/a/.%2e",
            "/..",
            "/a%",
            "/a%2",
            "/a%zz",
            // Consecutive slashes.
            "//a",
            "/a//b",
            "/a/b//",
            "///",
            // Needless percent-encoding of RFC 3986 unreserved characters.
            "/py/site/%73ecure/data",
            "/users/%31",
            "/%75sers/1",
            "/a/%7Euser",
            "/a/%2Ewell-known",
            // Control characters and invalid UTF-8.
            "/a%00b",
            "/a%0Ab",
            "/a%7Fb",
            "/a\x01b",
            "/%ff",
            "/%C0%AF",
        ] {
            assert!(check(path).is_err(), "{path}");
        }
        for path in [
            "/users/1",
            "/v1/items%3AbatchGet",
            "/a%20b%3a",
            "/caf%C3%A9",
            // A `%` is a `%`: what follows an encoded one is not decoded again.
            "/%2573ecure",
            "/a%252Fb",
            "/a/%252E%252E",
            // Dots within a segment are not dot segments.
            "/a/.../b",
            "/a/..b",
            "/.well-known/x",
            "/a/b.",
            // Trailing single slash is allowed.
            "/users/1/",
            "/",
        ] {
            assert_eq!(check(path), Ok(()), "{path}");
            assert!(
                matches!(prepare(path, PathPolicy::default()), Ok(Cow::Borrowed(_))),
                "{path}"
            );
        }
    }

    #[test]
    fn encoded_slashes_normalize_decodes_before_dot_and_duplicate_checks() {
        let policy = PathPolicy {
            encoded_slashes: PathAction::Normalize,
            duplicate_slashes: PathAction::Reject,
        };
        assert_eq!(
            prepare("/py/site/secure%2Fdata", policy).as_deref(),
            Ok("/py/site/secure/data")
        );
        assert_eq!(
            prepare("/py/items/1%2finternal", policy).as_deref(),
            Ok("/py/items/1/internal")
        );
        // Encoded `%` before `2F` stays literal `%2F` (not split).
        assert_eq!(prepare("/a%2F%252Fb", policy).as_deref(), Ok("/a/%252Fb"));
        // Remaining valid escapes stay encoded.
        assert_eq!(
            prepare("/a%2Fb%20c%3Ad", policy).as_deref(),
            Ok("/a/b%20c%3Ad")
        );
        // Dot segments revealed by decoding `%2F` are still refused.
        for bad in [
            "/a/..%2Fb",
            "/a%2F..%2Fb",
            "/a%2F.%2Fb",
            "/a/%2E%2E%2Fb",
            // Consecutive slashes produced by `%2F` follow `duplicate_slashes`.
            "/a%2F%2Fb",
            "/a/%2Fb",
            "/%2F",
            // Always-refused baseline still applies.
            "/a%5Cb",
            "/a/%73ecure",
            "/a%00b",
        ] {
            assert!(prepare(bad, policy).is_err(), "{bad}");
        }
    }

    #[test]
    fn duplicate_slashes_normalize_merges_runs() {
        let policy = PathPolicy {
            encoded_slashes: PathAction::Reject,
            duplicate_slashes: PathAction::Normalize,
        };
        assert_eq!(prepare("/a//b", policy).as_deref(), Ok("/a/b"));
        assert_eq!(prepare("//a///b//", policy).as_deref(), Ok("/a/b/"));
        assert_eq!(prepare("///", policy).as_deref(), Ok("/"));
        assert_eq!(prepare("/a//b%20c", policy).as_deref(), Ok("/a/b%20c"));
        // `%2F` is still refused, and dot segments / unreserved escapes still refused.
        for bad in ["/a%2Fb", "/a//..//b", "/a//.//b", "/a//%73ecure"] {
            assert!(prepare(bad, policy).is_err(), "{bad}");
        }
    }

    #[test]
    fn both_normalize_compose_in_order() {
        let policy = PathPolicy {
            encoded_slashes: PathAction::Normalize,
            duplicate_slashes: PathAction::Normalize,
        };
        assert_eq!(prepare("/a%2F%2Fb", policy).as_deref(), Ok("/a/b"));
        assert_eq!(prepare("/a/%2Fb//c%2F", policy).as_deref(), Ok("/a/b/c/"));
        assert_eq!(prepare("/%2F", policy).as_deref(), Ok("/"));
        // Dot segments are still refused even when both normalize.
        assert!(prepare("/a%2F%2F..%2Fb", policy).is_err());
    }

    #[test]
    fn decodes_each_segment_once() {
        assert!(matches!(decoded("/users/1"), Cow::Borrowed("/users/1")));
        assert_eq!(decoded("/v1/items%3AbatchGet"), "/v1/items:batchGet");
        assert_eq!(decoded("/caf%C3%A9"), "/café");
        assert_eq!(decoded("/%2573ecure"), "/%73ecure");
        assert_eq!(decoded("/%ff"), "/\u{FFFD}");
        // An encoded slash stays where it is.
        assert_eq!(decoded("/a%2Fb%20c"), "/a%2Fb c");
    }
}
