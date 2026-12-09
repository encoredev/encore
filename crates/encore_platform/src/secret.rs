//! A string that must not be logged.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A string whose value is a credential.
///
/// It exists to make leaking one hard rather than merely discouraged. `Debug`
/// prints a placeholder, so a token caught up in a `tracing` event, an
/// `anyhow` error chain, or a `dbg!` never reaches a log; and there is
/// deliberately no `Display`, so rendering the real value takes an explicit
/// [`expose`](Self::expose) at a call site a reviewer can see.
///
/// It is *not* protected memory: the value is a plain `String` and is not
/// zeroed on drop. The threat it addresses is accidental disclosure through
/// output, which is how CLI credentials actually escape — the Go CLI's platform
/// client trace-logged whole request and response bodies, tokens included.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wraps a credential value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The underlying value.
    ///
    /// Named to read as a deliberate act at the call site: anything that
    /// exposes a credential should be obvious when skimming a diff.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether there is no value, which for the credential file's optional
    /// fields is how the Go CLI spells "absent".
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0.is_empty() {
            f.write_str("Secret(empty)")
        } else {
            f.write_str("Secret(redacted)")
        }
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for Secret {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_never_reveals_the_value() {
        let secret = Secret::new("super-secret-token");
        let rendered = format!("{secret:?}");
        assert_eq!(rendered, "Secret(redacted)");
        assert!(!rendered.contains("super-secret-token"));
    }

    #[test]
    fn debug_distinguishes_empty_from_present() {
        assert_eq!(format!("{:?}", Secret::default()), "Secret(empty)");
    }

    #[test]
    fn serializes_as_a_bare_string() {
        let json = serde_json::to_string(&Secret::new("abc")).unwrap();
        assert_eq!(json, r#""abc""#);
        let parsed: Secret = serde_json::from_str(r#""abc""#).unwrap();
        assert_eq!(parsed.expose(), "abc");
    }
}
