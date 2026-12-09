use std::borrow::Cow;

pub const REDACTED: &str = "[REDACTED]";

/// The headers recorded as [`REDACTED`] unless credentials are recorded,
/// besides those configured and every Request Context field
/// (`x-encore-meta-ctx-`), which may hold anything an
/// app trusts: credentials, the platform's signature, and the call metadata
/// holding a caller's signature or auth data.
pub const REDACTED_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-encore-auth",
    "x-encore-meta-svc-auth",
    "x-encore-meta-authdata",
];

/// The query parameters whose values `url.full` redacts, as HTTP semantic
/// conventions list them.
const REDACTED_QUERY_PARAMS: &[&str] = &["AWSAccessKeyId", "Signature", "sig", "X-Goog-Signature"];

/// `path_and_query` (or a URL) with the values of [`REDACTED_QUERY_PARAMS`]
/// `REDACTED`.
pub fn redact_query(path_and_query: &str) -> Cow<'_, str> {
    redact_query_with(path_and_query, &[])
}

/// [`redact_query`], the values of the query parameters `names` holding
/// Sensitive Values `REDACTED` too: a name also matches its deep-object form
/// (`card` matches `card[number]`, plain or percent-encoded).
pub fn redact_query_with<'q>(path_and_query: &'q str, names: &[String]) -> Cow<'q, str> {
    let Some((path, query)) = path_and_query.split_once('?') else {
        return Cow::Borrowed(path_and_query);
    };
    let named = |key: &str| {
        names.iter().any(|name| {
            key == name
                || key.strip_prefix(name.as_str()).is_some_and(|rest| {
                    rest.starts_with('[') || rest.to_ascii_lowercase().starts_with("%5b")
                })
        })
    };
    let redacted = |pair: &str| {
        form_urlencoded::parse(pair.as_bytes())
            .next()
            .is_some_and(|(key, _)| REDACTED_QUERY_PARAMS.contains(&key.as_ref()) || named(&key))
    };
    if !query.split('&').any(redacted) {
        return Cow::Borrowed(path_and_query);
    }
    let query: Vec<Cow<'_, str>> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, _)) if redacted(pair) => Cow::Owned(format!("{key}=REDACTED")),
            _ => Cow::Borrowed(pair),
        })
        .collect();
    Cow::Owned(format!("{path}?{}", query.join("&")))
}

/// `path` with the segments of the parameters `names` of the route
/// `template` matched by `REDACTED`, a catch-all's whole remainder; the
/// template itself where the two do not line up, recording no values.
pub fn redact_path_params<'p>(path: &'p str, template: &str, names: &[String]) -> Cow<'p, str> {
    if names.is_empty() {
        return Cow::Borrowed(path);
    }
    let named = |segment: &str| {
        let name = segment.strip_prefix('{')?.strip_suffix('}')?;
        let (name, catch_all) = match name.strip_prefix('*') {
            Some(name) => (name, true),
            None => (name, false),
        };
        names.iter().any(|n| n == name).then_some(catch_all)
    };
    let path_segments: Vec<&str> = path.split('/').collect();
    let mut out: Vec<&str> = Vec::with_capacity(path_segments.len());
    let mut changed = false;
    for (i, segment) in template.split('/').enumerate() {
        match named(segment) {
            Some(true) => {
                out.push("REDACTED");
                return Cow::Owned(out.join("/"));
            }
            Some(false) => {
                if i >= path_segments.len() {
                    return Cow::Owned(template.to_string());
                }
                out.push("REDACTED");
                changed = true;
            }
            None => match path_segments.get(i) {
                Some(s) => out.push(s),
                None => return Cow::Owned(template.to_string()),
            },
        }
    }
    let template_len = template.split('/').count();
    match path_segments.len() - template_len.min(path_segments.len()) {
        0 => {}
        // A trailing slash the route also serves.
        1 if path_segments.last() == Some(&"") => out.push(""),
        _ => return Cow::Owned(template.to_string()),
    }
    match changed {
        true => Cow::Owned(out.join("/")),
        false => Cow::Borrowed(path),
    }
}

/// A `cookie` (or, `set_cookie`, a `set-cookie`) header's `value` with the
/// values of the cookies `names` `[REDACTED]`.
pub fn redact_cookies(value: &str, names: &[String], set_cookie: bool) -> String {
    if names.is_empty() {
        return value.to_string();
    }
    let redact = |pair: &str| match pair.split_once('=') {
        Some((name, _)) if names.iter().any(|n| n == name.trim()) => {
            format!("{name}={REDACTED}")
        }
        _ => pair.to_string(),
    };
    if set_cookie {
        // The cookie is the first pair; its attributes follow.
        return match value.split_once(';') {
            Some((pair, attrs)) => format!("{};{attrs}", redact(pair)),
            None => redact(value),
        };
    }
    value.split(';').map(redact).collect::<Vec<_>>().join(";")
}
