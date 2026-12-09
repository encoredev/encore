//! Span limits.

/// Limits applied to every span, at start (start attributes and links) and
/// at end. Excess attributes, events, and links are dropped and counted;
/// string values are truncated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_attrs: usize,
    /// Maximum length in bytes of a string value, each string array item,
    /// and the status message.
    pub max_attr_value_len: usize,
    pub max_events: usize,
    pub max_links: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_attrs: 128,
            max_attr_value_len: 4 * 1024,
            max_events: 128,
            max_links: 128,
        }
    }
}

impl Limits {
    /// The defaults with the OpenTelemetry span limit variables applied:
    /// `OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT`, `OTEL_ATTRIBUTE_VALUE_LENGTH_LIMIT`,
    /// `OTEL_SPAN_EVENT_COUNT_LIMIT`, `OTEL_SPAN_LINK_COUNT_LIMIT`.
    pub fn from_env() -> Self {
        Self::default().with_env(|k| std::env::var(k).ok())
    }

    /// Applies the span limit variables read through `get`; unparsable
    /// values are ignored.
    pub fn with_env(mut self, get: impl Fn(&str) -> Option<String>) -> Self {
        let num = |k: &str| get(k)?.trim().parse::<usize>().ok();
        if let Some(n) = num("OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT") {
            self.max_attrs = n;
        }
        if let Some(n) = num("OTEL_ATTRIBUTE_VALUE_LENGTH_LIMIT") {
            self.max_attr_value_len = n;
        }
        if let Some(n) = num("OTEL_SPAN_EVENT_COUNT_LIMIT") {
            self.max_events = n;
        }
        if let Some(n) = num("OTEL_SPAN_LINK_COUNT_LIMIT") {
            self.max_links = n;
        }
        self
    }
}

/// The longest prefix of `s` of at most `max` bytes ending on a char
/// boundary.
pub fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}
