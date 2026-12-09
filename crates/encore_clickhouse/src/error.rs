/// What a ClickHouse call can fail with.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum Error {
    /// The server refused or failed the query.
    #[error("{message}")]
    Server {
        /// ClickHouse's exception code, such as 60 for `UNKNOWN_TABLE`; 0
        /// when the server gave none.
        code: i32,
        /// The code's name, such as `UNKNOWN_TABLE`; empty when the message
        /// doesn't carry it.
        name: String,
        message: String,
    },
    /// The server can't be reached, or the database isn't configured.
    #[error("ClickHouse is unavailable: {0}")]
    Unavailable(String),
    /// The call was canceled.
    #[error("the ClickHouse call was canceled")]
    Canceled,
    /// The response couldn't be decoded.
    #[error("decode the ClickHouse response: {0}")]
    Decode(String),
    /// An argument the call can't use, such as an empty table name.
    #[error("{0}")]
    InvalidArgument(String),
    /// A query expected to return a row returned none.
    #[error("the query returned no rows")]
    NoRows,
    /// A query expected to return one row returned more.
    #[error("the query returned more than one row")]
    TooManyRows,
}

impl Error {
    /// The exception code of a server error.
    pub fn code(&self) -> Option<i32> {
        match self {
            Error::Server { code, .. } => Some(*code),
            _ => None,
        }
    }

    /// A short name of the error's kind, for telemetry's `error.type`.
    pub fn kind(&self) -> &str {
        match self {
            Error::Server { name, .. } if !name.is_empty() => name,
            Error::Server { .. } => "server",
            Error::Unavailable(_) => "unavailable",
            Error::Canceled => "canceled",
            Error::Decode(_) => "decode",
            Error::InvalidArgument(_) => "invalid_argument",
            Error::NoRows => "no_rows",
            Error::TooManyRows => "too_many_rows",
        }
    }

    /// A server error from an exception's text (`Code: 60. DB::Exception: …
    /// (UNKNOWN_TABLE) (version …)`), with the code from a header when the
    /// server sent one.
    pub(crate) fn from_exception(text: &str, header_code: Option<i32>) -> Error {
        let message = clean_exception(text);
        let code = header_code
            .or_else(|| code_in(&message))
            .unwrap_or_default();
        let name = name_in(&message).unwrap_or_default();
        Error::Server {
            code,
            name,
            message,
        }
    }
}

/// Finds an exception in a response body's tail: what the server writes after
/// the rows it sent when the query fails while streaming.
pub(crate) fn exception_in(body: &[u8]) -> Option<Error> {
    let text = String::from_utf8_lossy(body);
    let at = text.rfind("Code: ")?;
    code_in(&text[at..])?;
    Some(Error::from_exception(&text[at..], None))
}

fn code_in(text: &str) -> Option<i32> {
    let rest = &text[text.find("Code: ")? + 6..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// The last `(NAME)` of upper-case letters, digits and underscores.
fn name_in(text: &str) -> Option<String> {
    let mut best = None;
    let b = text.as_bytes();
    let mut i = 0;
    while let Some(off) = text[i..].find('(') {
        let start = i + off + 1;
        let mut j = start;
        while j < b.len() && (b[j].is_ascii_uppercase() || b[j].is_ascii_digit() || b[j] == b'_') {
            j += 1;
        }
        if j > start && b.get(j) == Some(&b')') && b[start].is_ascii_uppercase() {
            best = Some(text[start..j].to_string());
        }
        i = start;
    }
    best
}

/// Trims an exception's framing: trailing whitespace and the `__exception__`
/// block markers newer servers wrap it in.
fn clean_exception(text: &str) -> String {
    let mut lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty() && *l != "__exception__")
        .collect();
    // The block's trailer is `<length> <tag>`, after the message.
    if lines.len() > 1
        && let Some(last) = lines.last()
    {
        let mut parts = last.splitn(2, ' ');
        if parts.next().is_some_and(|n| n.parse::<u64>().is_ok()) && parts.next().is_some() {
            lines.pop();
        }
    }
    let start = lines.iter().position(|l| l.contains("Code: ")).unwrap_or(0);
    let text = lines[start..].join("\n");
    // Rows the server had sent before failing may precede it on its line.
    match text.find("Code: ") {
        Some(at) => text[at..].to_string(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exceptions() {
        let e = Error::from_exception(
            "Code: 60. DB::Exception: Unknown table expression identifier 'nope' in scope SELECT * FROM nope. (UNKNOWN_TABLE) (version 26.10.1.362 (official build))\n",
            None,
        );
        assert_eq!(e.code(), Some(60));
        assert!(matches!(&e, Error::Server { name, .. } if name == "UNKNOWN_TABLE"));
        let tail = b"\x01\x02rows...Code: 395. DB::Exception: boom: (FUNCTION_THROW_IF_VALUE_IS_NON_ZERO) (version 25.8)";
        let e = exception_in(tail).unwrap();
        assert_eq!(e.code(), Some(395));
        assert!(e.to_string().starts_with("Code: 395."));
        assert!(exception_in(b"no exception here").is_none());
        // Rows sent before an error answered with a status.
        let e = Error::from_exception(
            "\u{1}\u{4}rows\u{0}Code: 60. DB::Exception: x. (UNKNOWN_TABLE)",
            Some(60),
        );
        assert!(e.to_string().starts_with("Code: 60."), "{e}");
    }
}
