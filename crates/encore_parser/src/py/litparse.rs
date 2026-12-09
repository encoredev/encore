//! Decoding Python keyword arguments (`Type("name", field=value, ...)`) into typed
//! values — the Python analogue of [`crate::rs::litparse`]. Unlike Rust/Go (a
//! config *struct/object* literal as the second argument), the Pythonic SDK takes
//! the config as flat keyword arguments, so this reads `call.arguments.keywords`.
//! Only the value shapes the milestone-1 resources need are decoded: strings,
//! bools, ints (incl. unary-minus), duration strings, and tags.

use std::collections::HashMap;

use ruff_python_ast::{Expr, Keyword, Number, UnaryOp};
use ruff_text_size::{Ranged, TextRange};

use crate::ir::Tags;

/// A decoded set of keyword arguments: the values keyed by argument name (cloned so
/// they outlive the call). `**kwargs` splats (which have no name) are ignored.
pub struct Kwargs {
    fields: HashMap<String, Expr>,
}

impl Kwargs {
    /// Build a keyword-argument view from a constructor call's keywords.
    pub fn from_keywords(keywords: &[Keyword]) -> Self {
        let mut fields = HashMap::new();
        for kw in keywords {
            if let Some(name) = &kw.arg {
                fields.insert(name.to_string(), kw.value.clone());
            }
        }
        Self { fields }
    }

    /// The raw value expression for `field`, if present.
    pub fn get(&self, field: &str) -> Option<&Expr> {
        self.fields.get(field)
    }

    /// A string-literal field value.
    pub fn string(&self, field: &str) -> Option<String> {
        as_string(self.get(field)?)
    }

    /// A boolean-literal field value.
    pub fn bool(&self, field: &str) -> Option<bool> {
        match self.get(field)? {
            Expr::BooleanLiteral(b) => Some(b.value),
            _ => None,
        }
    }

    /// A duration-string field value (`"30s"`, `"24h"`), converted to whole
    /// milliseconds.
    pub fn duration_ms(&self, field: &str) -> Option<u64> {
        parse_duration_ms(&as_string(self.get(field)?)?)
    }
}

/// A declaration's `tags=` value: a dict literal whose keys and values are
/// string literals, `{"data": "pci"}`, written out because Encore reads it
/// when the app is built. Absent or `None`, no tags. What is wrong, and
/// where, otherwise. The keys and values are taken as written: the tag rules
/// are checked for every language in [`crate::validate`].
pub fn tags(value: Option<&Expr>) -> Result<Tags, (String, TextRange)> {
    let unreadable = |range| {
        (
            "tags must be a dict of string literals, written out: \
             `tags={\"data\": \"pci\"}`"
                .to_string(),
            range,
        )
    };
    let dict = match value {
        None | Some(Expr::NoneLiteral(_)) => return Ok(Tags::new()),
        Some(Expr::Dict(dict)) => dict,
        Some(other) => return Err(unreadable(other.range())),
    };
    let mut tags = Tags::new();
    for item in &dict.items {
        // `**other` has no key.
        let Some(key_expr) = &item.key else {
            return Err(unreadable(item.value.range()));
        };
        let Some(key) = as_string(key_expr) else {
            return Err(unreadable(key_expr.range()));
        };
        let Some(value) = as_string(&item.value) else {
            return Err(unreadable(item.value.range()));
        };
        if tags.insert(key.clone(), value).is_some() {
            return Err((format!("tag {key:?} is written twice"), key_expr.range()));
        }
    }
    Ok(tags)
}

/// A string-literal expression's value.
pub fn as_string(expr: &Expr) -> Option<String> {
    match expr {
        Expr::StringLiteral(s) => Some(s.value.to_str().to_string()),
        _ => None,
    }
}

/// A plain integer-literal expression's value (honoring an optional unary minus).
pub fn as_int(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::NumberLiteral(n) => match &n.value {
            Number::Int(i) => i.as_i64(),
            _ => None,
        },
        Expr::UnaryOp(u) if matches!(u.op, UnaryOp::USub) => as_int(&u.operand).map(|v| -v),
        _ => None,
    }
}

/// Parse a duration string (a sequence of `<number><unit>` terms, e.g. `"24h"`,
/// `"1h30m"`, `"100ms"`) into whole milliseconds. Units: `ms`, `s`, `m`, `h`, `d`.
/// `None` on malformed input. Mirrors [`crate::rs::litparse::parse_duration_ms`].
pub fn parse_duration_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total: u64 = 0;
    let mut saw_term = false;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
        let n: u64 = s[start..i].parse().ok()?;
        let ustart = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = &s[ustart..i];
        let ms = match unit {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            _ => return None,
        };
        total = total.checked_add(n.checked_mul(ms)?)?;
        saw_term = true;
    }
    saw_term.then_some(total)
}
