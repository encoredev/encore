//! Reading a filter: a CEL expression, parsed by the `cel` crate as policies'
//! are, of which a filter uses the part below; the names and values it may
//! use; and the pushing down of its negations.
//!
//! ```text
//! filter := filter "||" filter | filter "&&" filter | "!" filter
//!         | "(" filter ")" | test
//! test   := attr ("==" | "!=") STRING | STRING ("==" | "!=") attr
//!         | attr "in" "[" STRING ("," STRING)* "]"
//!         | attr "." "startsWith" "(" STRING ")"
//!         | "has" "(" "attrs" "." IDENT ")" | STRING "in" "attrs"
//! attr   := "attrs" "." IDENT | "attrs" "[" STRING "]"
//! ```
//!
//! CEL fails reading an attribute a message lacks. A filter reads it as the
//! empty string, as a policy reads a tag its subject lacks: no value a filter
//! compares with is empty, so a test of the value does not hold, and its
//! negation does. `has(attrs.k)` tells whether the message has it.

use cel::common::ast::{CallExpr, Expr as Cel, IdedExpr, LiteralValue, SourceInfo, operators};

use crate::{Condition, Error, Expr, MAX_NAME_BYTES, MAX_VALUE_BYTES, Test, attr, present_test};

pub(crate) fn parse(source: &str) -> Result<Expr, Error> {
    if source.trim().is_empty() {
        return Err(Error::new("the filter is empty"));
    }
    let read = match cel::parser::Parser::new().parse_with_source_info(source) {
        Ok((expr, info)) => Reader { info: &info }.condition(&expr),
        Err(errors) => Err(syntax_error(source, &errors)),
    };
    match read {
        Ok(node) => Ok(nnf(node, false)),
        Err(err) => Err(written_in_expr(source).unwrap_or(err)),
    }
}

/// A filter written in the expr subset filters were written in before they
/// were CEL, said in CEL.
fn written_in_expr(source: &str) -> Option<Error> {
    let expr = crate::legacy::parse(source).ok()?;
    Some(Error::new(format!(
        "filters are written in CEL, as policies are, not in expr: write `{expr}`"
    )))
}

/// The first of the parser's errors, at its column.
fn syntax_error(source: &str, errors: &cel::ParseErrors) -> Error {
    let Some(first) = errors.errors.first() else {
        return Error::new("the filter does not parse");
    };
    let message = format!("the filter does not parse: {}", first.msg);
    match char_offset(source, first.pos) {
        Some(offset) => Error::at_char(offset, message),
        None => Error::new(message),
    }
}

/// The character offset of a parser's (line, column), both from 1.
fn char_offset(source: &str, (line, column): (isize, isize)) -> Option<usize> {
    if line < 1 || column < 1 {
        return None;
    }
    let before: usize = source
        .split_inclusive('\n')
        .take(line as usize - 1)
        .map(|l| l.chars().count())
        .sum();
    Some(before + column as usize - 1)
}

/// A condition as written, before its negations are pushed down.
pub(crate) enum Node {
    Not(Box<Node>),
    All(Vec<Node>),
    Any(Vec<Node>),
    Test(Test),
}

/// Reads the parsed expression as a filter.
struct Reader<'a> {
    info: &'a SourceInfo,
}

impl Reader<'_> {
    fn err(&self, at: &IdedExpr, message: impl Into<String>) -> Error {
        match self.info.offset_for(at.id) {
            Some((start, _)) => Error::at_char(start as usize, message),
            None => Error::new(message),
        }
    }

    fn condition(&self, e: &IdedExpr) -> Result<Node, Error> {
        match &e.expr {
            Cel::Call(call) if call.target.is_none() => match call.func_name.as_str() {
                operators::LOGICAL_AND | operators::LOGICAL_OR => {
                    let nodes = call
                        .args
                        .iter()
                        .map(|a| self.condition(a))
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(if call.func_name == operators::LOGICAL_AND {
                        Node::All(nodes)
                    } else {
                        Node::Any(nodes)
                    })
                }
                operators::LOGICAL_NOT => Ok(Node::Not(Box::new(self.condition(&call.args[0])?))),
                operators::EQUALS | operators::NOT_EQUALS => self.comparison(e, call),
                operators::IN => self.membership(e, call),
                operators::LESS
                | operators::LESS_EQUALS
                | operators::GREATER
                | operators::GREATER_EQUALS => Err(self.err(
                    e,
                    "a filter cannot order values: attributes are strings, compared with `==`, \
                     `!=`, `in` and `startsWith`",
                )),
                operators::CONDITIONAL => Err(self.err(
                    e,
                    "a filter cannot choose with `?:`: combine tests with `&&`, `||` and `!`",
                )),
                "not" => Err(self.err(
                    e,
                    "negate a condition with `!`: `!(attrs.kind == \"test\")`",
                )),
                name => Err(self.function(e, name)),
            },
            Cel::Call(call) => self.method(e, call),
            Cel::Select(select) if select.test => {
                let Cel::Ident(attrs) = &select.operand.expr else {
                    return Err(self.err(
                        e,
                        "`has` tests whether a message has an attribute: `has(attrs.region)`",
                    ));
                };
                self.attrs(&select.operand, attrs)?;
                let name = self.name(e, &select.field)?;
                Ok(present(name))
            }
            Cel::Comprehension(_) => Err(self.err(
                e,
                "a filter cannot use macros such as `exists` and `all`: it tests attributes \
                 with `==`, `!=`, `in`, `startsWith` and `has`",
            )),
            Cel::Literal(LiteralValue::Boolean(_)) => Err(self.err(
                e,
                "a filter is made of tests of attributes: `true` and `false` are not",
            )),
            Cel::Ident(name) if name == "attrs" => Err(self.err(
                e,
                "`attrs` is tested by one of its attributes, as `attrs.region == \"eu\"`, or \
                 with `has(attrs.region)`",
            )),
            Cel::Ident(name) => Err(self.unknown(e, name)),
            _ => match self.attribute(e)? {
                Some(name) => Err(self.err(
                    e,
                    format!(
                        "an attribute is a string, not a condition: compare it, as \
                         `{} == \"v\"`, or test whether a message has it, with `{}`",
                        attr(&name),
                        present_test(&name, false),
                    ),
                )),
                None => Err(self.err(
                    e,
                    "expected a test of an attribute, as `attrs.region == \"eu\"`, or of \
                     whether a message has one, as `has(attrs.region)`",
                )),
            },
        }
    }

    /// `attrs.k == "v"`, or `!=`, either way round.
    fn comparison(&self, e: &IdedExpr, call: &CallExpr) -> Result<Node, Error> {
        let negated = call.func_name == operators::NOT_EQUALS;
        let (l, r) = (&call.args[0], &call.args[1]);
        for (side, other) in [(l, r), (r, l)] {
            let Cel::Call(not) = &side.expr else {
                continue;
            };
            if not.func_name != operators::LOGICAL_NOT {
                continue;
            }
            let attribute = match self.attribute(&not.args[0]) {
                Ok(Some(name)) => attr(&name),
                _ => "attrs.k".into(),
            };
            let value = string(other).unwrap_or("v");
            let (op, flipped) = if negated { ("!=", "==") } else { ("==", "!=") };
            return Err(self.err(
                side,
                format!(
                    "`!` negates a condition, not a value: write `!({attribute} {op} \
                     \"{value}\")`, or `{attribute} {flipped} \"{value}\"`"
                ),
            ));
        }
        let (attribute, value) = match (self.attribute(l)?, self.attribute(r)?) {
            (Some(_), Some(_)) => {
                return Err(self.err(
                    e,
                    "an attribute is compared with a string: a filter cannot compare two \
                     attributes",
                ));
            }
            (Some(name), None) => (name, self.value(r)?),
            (None, Some(name)) => (name, self.value(l)?),
            (None, None) => return Err(self.not_attribute(e, call)),
        };
        Ok(Node::Test(Test {
            attribute,
            condition: Condition::In(vec![value]),
            negated,
        }))
    }

    /// Why a comparison of neither side an attribute cannot be used.
    fn not_attribute(&self, e: &IdedExpr, call: &CallExpr) -> Error {
        for side in &call.args {
            match &side.expr {
                Cel::Ident(name) if name == "attrs" => {
                    return self.err(
                        side,
                        "`attrs` is tested by one of its attributes, as `attrs.region == \"eu\"`, \
                         or with `has(attrs.region)`",
                    );
                }
                Cel::Ident(name) => return self.unknown(side, name),
                Cel::Call(c) if c.func_name.starts_with(|c: char| c.is_ascii_alphabetic()) => {
                    return self.function(side, &c.func_name);
                }
                _ => {}
            }
        }
        self.err(
            e,
            "a comparison tests an attribute, as `attrs.region == \"eu\"`",
        )
    }

    /// `attrs.k in ["a", "b"]`, or `"k" in attrs`.
    fn membership(&self, e: &IdedExpr, call: &CallExpr) -> Result<Node, Error> {
        let (l, r) = (&call.args[0], &call.args[1]);
        if matches!(&r.expr, Cel::Ident(attrs) if attrs == "attrs") {
            let Some(name) = string(l) else {
                return Err(self.err(
                    l,
                    "a test of whether a message has an attribute names it in quotes, as \
                     `\"region\" in attrs`, or is written `has(attrs.region)`",
                ));
            };
            return Ok(present(self.name(l, name)?));
        }
        let Some(attribute) = self.attribute(l)? else {
            return Err(self.err(
                e,
                "`in` tests an attribute against a list, as `attrs.region in [\"eu\", \"us\"]`, \
                 or whether a message has one, as `\"region\" in attrs`",
            ));
        };
        let Cel::List(list) = &r.expr else {
            return Err(self.err(r, "expected a list of strings: `[\"a\", \"b\"]`"));
        };
        if list.elements.is_empty() {
            return Err(self.err(r, "the list is empty"));
        }
        let mut values: Vec<String> = Vec::new();
        for element in &list.elements {
            let value = self.value(element)?;
            if !values.contains(&value) {
                values.push(value);
            }
        }
        Ok(Node::Test(Test {
            attribute,
            condition: Condition::In(values),
            negated: false,
        }))
    }

    /// A call with a target: `attrs.k.startsWith("p")`.
    fn method(&self, e: &IdedExpr, call: &CallExpr) -> Result<Node, Error> {
        let target = call.target.as_deref().expect("a method has a target");
        match call.func_name.as_str() {
            "startsWith" => {
                let Some(attribute) = self.attribute(target)? else {
                    return Err(self.err(
                        e,
                        "`startsWith` tests an attribute: `attrs.kind.startsWith(\"test-\")`",
                    ));
                };
                let [prefix] = call.args.as_slice() else {
                    return Err(self.err(e, "`startsWith` takes one string"));
                };
                Ok(Node::Test(Test {
                    attribute,
                    condition: Condition::HasPrefix(self.value(prefix)?),
                    negated: false,
                }))
            }
            name => Err(self.function(e, name)),
        }
    }

    /// Why a filter cannot call `name`.
    fn function(&self, e: &IdedExpr, name: &str) -> Error {
        if matches!(name, "endsWith" | "contains" | "matches") {
            return self.err(
                e,
                format!(
                    "`{name}` is not supported: GCP Pub/Sub's filters can only match the start \
                     of a value, with `startsWith`"
                ),
            );
        }
        if name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            return self.err(
                e,
                format!(
                    "a filter cannot call `{name}`: it tests attributes with `==`, `!=`, `in`, \
                     `startsWith` and `has`"
                ),
            );
        }
        // An operator: arithmetic, or an index of something besides `attrs`.
        self.err(
            e,
            "expected a test of an attribute, as `attrs.region == \"eu\"`, or of whether a \
             message has one, as `has(attrs.region)`",
        )
    }

    fn unknown(&self, e: &IdedExpr, name: &str) -> Error {
        self.err(
            e,
            format!("unknown name `{name}`: a filter reads the message's attributes as `attrs`"),
        )
    }

    /// Checks `e`, the identifier `name`, is `attrs`.
    fn attrs(&self, e: &IdedExpr, name: &str) -> Result<(), Error> {
        if name == "attrs" {
            Ok(())
        } else {
            Err(self.unknown(e, name))
        }
    }

    /// The attribute `e` reads, if it reads one: `attrs.k` or `attrs["k"]`.
    fn attribute(&self, e: &IdedExpr) -> Result<Option<String>, Error> {
        match &e.expr {
            Cel::Select(select) if !select.test => match &select.operand.expr {
                Cel::Ident(name) => {
                    self.attrs(&select.operand, name)?;
                    Ok(Some(self.name(e, &select.field)?))
                }
                _ if self.attribute(&select.operand)?.is_some() => Err(self.err(
                    e,
                    "an attribute is a string, which has no fields; one whose name has a `.` is \
                     written `attrs[\"a.b\"]`",
                )),
                _ => Ok(None),
            },
            Cel::Call(call) if call.func_name == operators::INDEX && call.target.is_none() => {
                let (on, key) = (&call.args[0], &call.args[1]);
                let Cel::Ident(name) = &on.expr else {
                    return Ok(None);
                };
                self.attrs(on, name)?;
                match string(key) {
                    Some(name) => Ok(Some(self.name(key, name)?)),
                    None => Err(self.err(
                        key,
                        "expected an attribute's name in quotes: `attrs[\"name\"]`",
                    )),
                }
            }
            _ => Ok(None),
        }
    }

    /// `name`, an attribute's name at `e`, checked.
    fn name(&self, e: &IdedExpr, name: &str) -> Result<String, Error> {
        check_name(name).map_err(|message| self.err(e, message))?;
        Ok(name.to_string())
    }

    /// The string `e` is, to compare with.
    fn value(&self, e: &IdedExpr) -> Result<String, Error> {
        let message = match &e.expr {
            Cel::Literal(LiteralValue::String(value)) => {
                let value = value.inner();
                return match check_value(value) {
                    Ok(()) => Ok(value.to_string()),
                    Err(message) => Err(self.err(e, message)),
                };
            }
            Cel::Literal(
                LiteralValue::Int(_) | LiteralValue::UInt(_) | LiteralValue::Double(_),
            ) => "attributes are strings: write a number in quotes, as `\"42\"`",
            Cel::Literal(LiteralValue::Boolean(_)) => {
                "attributes are strings: write `true` or `false` in quotes, as `\"true\"`"
            }
            Cel::Literal(LiteralValue::Bytes(_)) => "a value is a string, not bytes",
            Cel::Literal(LiteralValue::Null) => {
                "attributes are strings: test whether a message has one with `has(attrs.k)`"
            }
            _ if self.attribute(e)?.is_some() => {
                "an attribute is compared with a string: a filter cannot compare two attributes"
            }
            _ => "expected a string, in quotes",
        };
        Err(self.err(e, message))
    }
}

/// The string `e` is, if it is a string literal.
fn string(e: &IdedExpr) -> Option<&str> {
    match &e.expr {
        Cel::Literal(LiteralValue::String(s)) => Some(s.inner()),
        _ => None,
    }
}

fn present(attribute: String) -> Node {
    Node::Test(Test {
        attribute,
        condition: Condition::Present,
        negated: false,
    })
}

/// The names SNS reads as keywords of a filter policy, which an attribute
/// cannot have: SNS would read a policy testing it as using the keyword.
const SNS_KEYWORDS: &[&str] = &[
    "prefix",
    "suffix",
    "anything-but",
    "numeric",
    "exists",
    "equals-ignore-case",
    "cidr",
    "wildcard",
];

/// Checks `name` is one an attribute can have on both providers, and that
/// Encore leaves to the app: why not, if not.
pub(crate) fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("an attribute's name is not empty".into());
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(format!(
            "an attribute's name is at most {MAX_NAME_BYTES} bytes"
        ));
    }
    if let Some(c) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
    {
        return Err(format!(
            "the attribute `{name}` has a `{c}`: Amazon SNS's attribute names have only \
             letters, digits, `_`, `-` and `.`"
        ));
    }
    if name.starts_with('.') || name.ends_with('.') || name.contains("..") {
        return Err(format!(
            "the attribute `{name}` cannot be published on Amazon SNS, whose attribute names \
             do not start or end with `.`, nor have two in a row"
        ));
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("aws.") || lower.starts_with("amazon.") {
        return Err(format!(
            "the attribute `{name}` has a name Amazon SNS reserves: `AWS.` and `Amazon.`"
        ));
    }
    if lower.starts_with("goog") {
        return Err(format!(
            "the attribute `{name}` has a name GCP Pub/Sub reserves: those starting with `goog`"
        ));
    }
    if lower.starts_with("encore_") || lower.starts_with("encore-") {
        return Err(format!(
            "the attribute `{name}` has a name Encore reserves: those starting with `encore_` \
             or `encore-` are Encore's own, such as a message's trace, Request Context and \
             content type"
        ));
    }
    if SNS_KEYWORDS.contains(&name) {
        return Err(format!(
            "an attribute cannot be named `{name}`: Amazon SNS's filter policies have it as \
             a keyword"
        ));
    }
    Ok(())
}

/// Checks `value` is one an attribute can have, and that neither cloud
/// needs escaped: why not, if not.
pub(crate) fn check_value(value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(
            "a filter cannot compare with an empty string: an attribute's value is never empty"
                .into(),
        );
    }
    if value.len() > MAX_VALUE_BYTES {
        return Err(format!(
            "an attribute's value is at most {MAX_VALUE_BYTES} bytes"
        ));
    }
    if value.contains('"') {
        return Err("a value cannot contain `\"`".into());
    }
    if value.contains('\\') {
        return Err("a value cannot contain `\\`".into());
    }
    if value.chars().any(char::is_control) {
        return Err("a value cannot contain a control character".into());
    }
    Ok(())
}

/// `node`, negated if `negate`, with its negations pushed down to its tests.
pub(crate) fn nnf(node: Node, negate: bool) -> Expr {
    match node {
        Node::Not(node) => nnf(*node, !negate),
        Node::All(nodes) => join(!negate, nodes.into_iter().map(|n| nnf(n, negate))),
        Node::Any(nodes) => join(negate, nodes.into_iter().map(|n| nnf(n, negate))),
        Node::Test(test) => Expr::Test(Test {
            negated: test.negated != negate,
            ..test
        }),
    }
}

/// `exprs` joined by AND when `all`, OR otherwise, with an operand of the
/// same kind flattened into it.
fn join(all: bool, exprs: impl Iterator<Item = Expr>) -> Expr {
    let mut out = Vec::new();
    for expr in exprs {
        match expr {
            Expr::AllOf(inner) if all => out.extend(inner),
            Expr::AnyOf(inner) if !all => out.extend(inner),
            expr => out.push(expr),
        }
    }
    if out.len() == 1 {
        return out.pop().expect("one");
    }
    if all {
        Expr::AllOf(out)
    } else {
        Expr::AnyOf(out)
    }
}
