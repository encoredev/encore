//! Subscription filters: which of a topic's messages a subscription receives.
//!
//! A filter is a condition on a message's attributes, written in a subset of
//! [CEL](https://cel.dev), the language policies are written in:
//!
//! ```text
//! attrs.region in ["eu-west-1", "eu-north-1"] && !attrs.kind.startsWith("test-")
//! ```
//!
//! The subset is what both GCP Pub/Sub's subscription filters and Amazon
//! SNS's filter policies can express, so a filter means the same wherever the
//! app runs. [`Filter::parse`] reads one and checks it fits both providers'
//! limits, by rendering it as each would take it: [`Filter::gcp`] and
//! [`Filter::sns`]. [`Filter::matches`] evaluates it, for where Encore delivers
//! messages itself, which takes the tree the metadata holds with
//! [`Filter::from_expr`] and needs no parser: reading the source is the
//! `parse` feature's. The design, and why, is in the parser's ADR 0013.

use std::fmt;

mod gcp;
#[cfg(feature = "parse")]
mod legacy;
#[cfg(feature = "parse")]
mod parse;
mod sns;

#[cfg(all(test, feature = "parse"))]
mod tests;

pub use sns::SnsPolicy;

/// The longest filter GCP Pub/Sub accepts, in bytes.
pub const GCP_MAX_FILTER_BYTES: usize = 256;
/// The most value combinations an Amazon SNS filter policy may have.
pub const SNS_MAX_COMBINATIONS: usize = 150;
/// The most attributes an Amazon SNS filter policy may name.
pub const SNS_MAX_KEYS: usize = 5;
/// The longest attribute name, in bytes: GCP's limit on keys (SNS allows 256
/// characters).
pub const MAX_NAME_BYTES: usize = 256;
/// The longest value a filter can compare with, in bytes: GCP's limit on
/// attribute values. A longer one could never be published.
pub const MAX_VALUE_BYTES: usize = 1024;

/// A checked filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    expr: Expr,
}

/// A filter's condition, with every negation pushed down to a test: an
/// [`Expr::AllOf`] holds no `AllOf`, and an [`Expr::AnyOf`] no `AnyOf`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Expr {
    /// Every one holds. Two or more.
    AllOf(Vec<Expr>),
    /// At least one holds. Two or more.
    AnyOf(Vec<Expr>),
    Test(Test),
}

/// A test of one attribute.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Test {
    /// The attribute's name.
    pub attribute: String,
    pub condition: Condition,
    /// The test holds where its condition does not, which includes when the
    /// message does not have the attribute.
    pub negated: bool,
}

/// What a [`Test`] checks of its attribute. A condition on the value does not
/// hold when the message does not have the attribute.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Condition {
    /// The message has the attribute.
    Present,
    /// Its value is one of these: one or more, distinct, none empty.
    In(Vec<String>),
    /// Its value starts with this, which is not empty.
    HasPrefix(String),
}

impl Filter {
    /// Reads `source`, and checks that GCP Pub/Sub and Amazon SNS can both
    /// take it.
    #[cfg(feature = "parse")]
    pub fn parse(source: &str) -> Result<Filter, Error> {
        let filter = Filter {
            expr: parse::parse(source)?,
        };
        filter.check()?;
        Ok(filter)
    }

    /// The filter whose condition is `expr`, as [`Filter::parse`] made it:
    /// from the tree the metadata holds, which the parser checked. It is not
    /// checked again.
    pub fn from_expr(expr: Expr) -> Filter {
        Filter { expr }
    }

    /// The condition.
    pub fn expr(&self) -> &Expr {
        &self.expr
    }

    /// Whether a message with these attributes passes: `attr` gives an
    /// attribute's value by its name.
    pub fn matches<'a>(&self, attr: impl Fn(&str) -> Option<&'a str>) -> bool {
        self.expr.matches(&attr)
    }

    /// The filter as a GCP Pub/Sub subscription's `filter`.
    pub fn gcp(&self) -> String {
        gcp::render(&self.expr)
    }

    /// The filter as an Amazon SNS subscription's `FilterPolicy`, with the
    /// `FilterPolicyScope` `MessageAttributes`.
    pub fn sns(&self) -> Result<SnsPolicy, Error> {
        sns::render(&self.expr)
    }

    #[cfg(feature = "parse")]
    fn check(&self) -> Result<(), Error> {
        let gcp = self.gcp();
        if gcp.len() > GCP_MAX_FILTER_BYTES {
            return Err(Error::new(format!(
                "the filter is too long for GCP Pub/Sub, which takes filters of at most \
                 {GCP_MAX_FILTER_BYTES} bytes; as GCP takes it, it is {} bytes: {gcp}",
                gcp.len()
            )));
        }
        let sns = self.sns()?;
        if sns.keys > SNS_MAX_KEYS {
            return Err(Error::new(format!(
                "the filter tests {} attributes, and Amazon SNS takes filters testing at most \
                 {SNS_MAX_KEYS}",
                sns.keys
            )));
        }
        if sns.combinations > SNS_MAX_COMBINATIONS {
            return Err(Error::new(format!(
                "the filter is too complex for Amazon SNS: it has {} combinations of values, \
                 and SNS takes at most {SNS_MAX_COMBINATIONS}. A test of several values counts \
                 each, a negated test counts two, and the counts of tests that must all hold \
                 multiply",
                sns.combinations
            )));
        }
        Ok(())
    }
}

impl Expr {
    /// Whether a message with these attributes passes: `attr` gives an
    /// attribute's value by its name.
    pub fn matches<'a>(&self, attr: &impl Fn(&str) -> Option<&'a str>) -> bool {
        match self {
            Expr::AllOf(exprs) => exprs.iter().all(|e| e.matches(attr)),
            Expr::AnyOf(exprs) => exprs.iter().any(|e| e.matches(attr)),
            Expr::Test(test) => test.matches(attr(&test.attribute)),
        }
    }
}

impl Test {
    /// Whether the test holds of an attribute with this value, or of a
    /// missing one.
    pub fn matches(&self, value: Option<&str>) -> bool {
        let holds = match (&self.condition, value) {
            (Condition::Present, value) => value.is_some(),
            (_, None) => false,
            (Condition::In(values), Some(v)) => values.iter().any(|x| x == v),
            (Condition::HasPrefix(prefix), Some(v)) => v.starts_with(prefix.as_str()),
        };
        holds != self.negated
    }
}

/// The condition as a filter says it, the way [`Filter::parse`] reads it.
impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (exprs, sep) = match self {
            Expr::Test(test) => return test.fmt(f),
            Expr::AllOf(exprs) => (exprs, " && "),
            Expr::AnyOf(exprs) => (exprs, " || "),
        };
        for (i, expr) in exprs.iter().enumerate() {
            if i > 0 {
                f.write_str(sep)?;
            }
            match expr {
                Expr::Test(_) => write!(f, "{expr}")?,
                _ => write!(f, "({expr})")?,
            }
        }
        Ok(())
    }
}

/// The test as a filter says it, the way [`Filter::parse`] reads it.
impl fmt::Display for Test {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let attr = attr(&self.attribute);
        let not = if self.negated { "!" } else { "" };
        match &self.condition {
            Condition::Present => f.write_str(&present_test(&self.attribute, self.negated)),
            Condition::In(values) if values.len() == 1 => {
                let op = if self.negated { "!=" } else { "==" };
                write!(f, "{attr} {op} \"{}\"", values[0])
            }
            Condition::In(values) => {
                let list: Vec<String> = values.iter().map(|v| format!("\"{v}\"")).collect();
                let test = format!("{attr} in [{}]", list.join(", "));
                if self.negated {
                    write!(f, "!({test})")
                } else {
                    f.write_str(&test)
                }
            }
            Condition::HasPrefix(prefix) => write!(f, "{not}{attr}.startsWith(\"{prefix}\")"),
        }
    }
}

/// The words CEL reserves, which cannot follow `attrs.`.
const RESERVED: &[&str] = &[
    "as",
    "break",
    "const",
    "continue",
    "else",
    "false",
    "for",
    "function",
    "if",
    "import",
    "in",
    "let",
    "loop",
    "namespace",
    "null",
    "package",
    "return",
    "true",
    "var",
    "void",
    "while",
];

/// Whether `name` can be written `attrs.name`.
fn is_ident(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !RESERVED.contains(&name)
}

/// A read of the attribute `name`, as a filter writes it.
pub(crate) fn attr(name: &str) -> String {
    if is_ident(name) {
        format!("attrs.{name}")
    } else {
        format!("attrs[\"{name}\"]")
    }
}

/// A test of whether a message has the attribute `name`, as a filter writes
/// it, or its negation.
pub(crate) fn present_test(name: &str, negated: bool) -> String {
    match (is_ident(name), negated) {
        (true, false) => format!("has(attrs.{name})"),
        (true, true) => format!("!has(attrs.{name})"),
        (false, false) => format!("\"{name}\" in attrs"),
        (false, true) => format!("!(\"{name}\" in attrs)"),
    }
}

/// Why a filter cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    message: String,
    /// The column it is at, from 1, when it is at one place.
    column: Option<usize>,
}

impl Error {
    fn new(message: impl Into<String>) -> Self {
        Error {
            message: message.into(),
            column: None,
        }
    }

    /// At the byte `offset` of `source`.
    #[cfg(feature = "parse")]
    fn at(source: &str, offset: usize, message: impl Into<String>) -> Self {
        Self::at_char(source[..offset.min(source.len())].chars().count(), message)
    }

    /// At the character `offset` of the source.
    #[cfg(feature = "parse")]
    fn at_char(offset: usize, message: impl Into<String>) -> Self {
        Error {
            message: message.into(),
            column: Some(offset + 1),
        }
    }

    /// What is wrong.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The column it is at, from 1, when it is at one place.
    pub fn column(&self) -> Option<usize> {
        self.column
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.column {
            Some(column) => write!(f, "{}, at column {column}", self.message),
            None => f.write_str(&self.message),
        }
    }
}

impl std::error::Error for Error {}
