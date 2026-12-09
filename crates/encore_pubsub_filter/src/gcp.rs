//! A filter as GCP Pub/Sub takes it: a subscription's `filter` expression.
//!
//! GCP's language has `=`, `!=`, `hasPrefix`, `:` for presence, and `AND`,
//! `OR` and `NOT`, with parentheses wherever `AND` and `OR` mix. Its `!=` and
//! `NOT` hold for a message without the attribute, as a negated test does.

use crate::{Condition, Expr, Test};

/// How an operand is joined, for whether it needs parentheses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Single,
    All,
    Any,
}

pub(crate) fn render(expr: &Expr) -> String {
    render_kind(expr).0
}

fn render_kind(expr: &Expr) -> (String, Kind) {
    match expr {
        Expr::AllOf(exprs) => (join(exprs, " AND ", Kind::Any), Kind::All),
        Expr::AnyOf(exprs) => (join(exprs, " OR ", Kind::All), Kind::Any),
        Expr::Test(test) => test_kind(test),
    }
}

/// `exprs` joined by `sep`, with those of the kind `clash` parenthesized.
fn join(exprs: &[Expr], sep: &str, clash: Kind) -> String {
    exprs
        .iter()
        .map(|e| match render_kind(e) {
            (s, kind) if kind == clash => format!("({s})"),
            (s, _) => s,
        })
        .collect::<Vec<_>>()
        .join(sep)
}

fn test_kind(test: &Test) -> (String, Kind) {
    let not = if test.negated { "NOT " } else { "" };
    match &test.condition {
        Condition::Present => (
            format!("{not}attributes:{}", key(&test.attribute)),
            Kind::Single,
        ),
        Condition::HasPrefix(prefix) => (
            format!(
                "{not}hasPrefix(attributes.{}, \"{prefix}\")",
                key(&test.attribute)
            ),
            Kind::Single,
        ),
        Condition::In(values) => {
            let (op, sep, kind) = if test.negated {
                ("!=", " AND ", Kind::All)
            } else {
                ("=", " OR ", Kind::Any)
            };
            let parts: Vec<String> = values
                .iter()
                .map(|v| format!("attributes.{} {op} \"{v}\"", key(&test.attribute)))
                .collect();
            let kind = if parts.len() == 1 { Kind::Single } else { kind };
            (parts.join(sep), kind)
        }
    }
}

/// An attribute's name as GCP writes it after `attributes.` or
/// `attributes:`, quoted when it has other characters than letters, digits,
/// `-` and `_`. A name has no `"` or `\`: those are not in SNS's names.
fn key(name: &str) -> String {
    if name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        name.to_string()
    } else {
        format!("\"{name}\"")
    }
}
