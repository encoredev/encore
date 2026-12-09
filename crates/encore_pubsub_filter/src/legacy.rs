//! Reading a filter written in the subset of the expr language filters were
//! written in before they were CEL (ADR 0013). It is kept only to say what a
//! filter written so is in CEL: [`crate::parse`] suggests the rewrite.
//!
//! ```text
//! filter := any
//! any    := all (("or" | "||") all)*
//! all    := unary (("and" | "&&") unary)*
//! unary  := ("not" | "!") unary | "(" any ")" | test
//! test   := attr ("==" | "!=") STRING
//!         | attr ("in" | "not in") "[" STRING ("," STRING)* ","? "]"
//!         | attr "startsWith" STRING
//!         | STRING ("in" | "not in") "attrs"
//! attr   := "attrs" "." IDENT | "attrs" "[" STRING "]"
//! ```
//!
//! `not` applies to a parenthesized condition, or another `not`: in expr it
//! binds tighter than `==`, so `not attrs.k == "v"` would compare `not
//! attrs.k` with `"v"` there. Requiring the parentheses keeps every filter
//! meaning in expr what it means here.

use crate::parse::{Node, check_name, check_value, nnf};
use crate::{Condition, Error, Expr, Test};

pub(crate) fn parse(source: &str) -> Result<Expr, Error> {
    let tokens = lex(source)?;
    let mut parser = Parser {
        source,
        tokens,
        pos: 0,
    };
    if parser.peek().tok == Tok::Eof {
        return Err(Error::new("the filter is empty"));
    }
    let node = parser.any()?;
    let next = parser.peek();
    if next.tok != Tok::Eof {
        return Err(parser.err_at(next, "expected `and`, `or`, or the end of the filter"));
    }
    Ok(nnf(node, false))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Str(String),
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Dot,
    EqEq,
    NotEq,
    Bang,
    AndAnd,
    OrOr,
    Eof,
}

#[derive(Debug, Clone)]
struct Token {
    tok: Tok,
    /// Its byte offset in the source.
    at: usize,
}

fn lex(source: &str) -> Result<Vec<Token>, Error> {
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = source[i..].chars().next().expect("in bounds");
        let at = i;
        let two = source.get(i..i + 2).unwrap_or("");
        let tok = match c {
            c if c.is_whitespace() => {
                i += c.len_utf8();
                continue;
            }
            '"' | '\'' => {
                let (value, end) = string(source, i, c)?;
                i = end;
                tokens.push(Token {
                    tok: Tok::Str(value),
                    at,
                });
                continue;
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let end = source[i..]
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .map_or(source.len(), |n| i + n);
                let ident = source[i..end].to_string();
                i = end;
                tokens.push(Token {
                    tok: Tok::Ident(ident),
                    at,
                });
                continue;
            }
            _ if two == "==" => Tok::EqEq,
            _ if two == "!=" => Tok::NotEq,
            _ if two == "&&" => Tok::AndAnd,
            _ if two == "||" => Tok::OrOr,
            '!' => Tok::Bang,
            '(' => Tok::LParen,
            ')' => Tok::RParen,
            '[' => Tok::LBracket,
            ']' => Tok::RBracket,
            ',' => Tok::Comma,
            '.' => Tok::Dot,
            '=' => return Err(Error::at(source, at, "compare with `==`, not `=`")),
            c if c.is_ascii_digit() || c == '-' => {
                return Err(Error::at(
                    source,
                    at,
                    "attributes are strings: write a number in quotes, as `\"42\"`",
                ));
            }
            '<' | '>' => {
                return Err(Error::at(
                    source,
                    at,
                    "a filter cannot order values: attributes are strings, compared with \
                     `==`, `!=`, `in`, `not in` and `startsWith`",
                ));
            }
            c => return Err(Error::at(source, at, format!("unexpected `{c}`"))),
        };
        i += match tok {
            Tok::EqEq | Tok::NotEq | Tok::AndAnd | Tok::OrOr => 2,
            _ => 1,
        };
        tokens.push(Token { tok, at });
    }
    tokens.push(Token {
        tok: Tok::Eof,
        at: source.len(),
    });
    Ok(tokens)
}

/// The string literal opening with `quote` at `start`, and the offset after
/// it. It has no escapes: a value cannot contain a backslash, nor a control
/// character.
fn string(source: &str, start: usize, quote: char) -> Result<(String, usize), Error> {
    let body = start + 1;
    for (n, c) in source[body..].char_indices() {
        let at = body + n;
        if c == quote {
            return Ok((source[body..at].to_string(), at + 1));
        }
        if c == '\\' {
            return Err(Error::at(
                source,
                at,
                "a filter's strings have no escapes: a value cannot contain `\\`",
            ));
        }
        if c.is_control() {
            return Err(Error::at(
                source,
                at,
                "a value cannot contain a control character",
            ));
        }
    }
    Err(Error::at(source, start, "the string is not closed"))
}

struct Parser<'s> {
    source: &'s str,
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn peek_at(&self, n: usize) -> &Tok {
        &self.tokens[(self.pos + n).min(self.tokens.len() - 1)].tok
    }

    fn next(&mut self) -> Token {
        let token = self.tokens[self.pos].clone();
        if token.tok != Tok::Eof {
            self.pos += 1;
        }
        token
    }

    fn is_ident(&self, name: &str) -> bool {
        matches!(&self.peek().tok, Tok::Ident(id) if id == name)
    }

    fn err_at(&self, token: &Token, message: impl Into<String>) -> Error {
        Error::at(self.source, token.at, message)
    }

    fn any(&mut self) -> Result<Node, Error> {
        let mut nodes = vec![self.all()?];
        while self.peek().tok == Tok::OrOr || self.is_ident("or") {
            self.next();
            nodes.push(self.all()?);
        }
        Ok(if nodes.len() == 1 {
            nodes.pop().expect("one")
        } else {
            Node::Any(nodes)
        })
    }

    fn all(&mut self) -> Result<Node, Error> {
        let mut nodes = vec![self.unary()?];
        while self.peek().tok == Tok::AndAnd || self.is_ident("and") {
            self.next();
            nodes.push(self.unary()?);
        }
        Ok(if nodes.len() == 1 {
            nodes.pop().expect("one")
        } else {
            Node::All(nodes)
        })
    }

    fn unary(&mut self) -> Result<Node, Error> {
        if self.peek().tok == Tok::Bang || self.is_ident("not") {
            let not = self.next();
            let operand = self.peek();
            let negatable = operand.tok == Tok::LParen
                || operand.tok == Tok::Bang
                || matches!(&operand.tok, Tok::Ident(id) if id == "not");
            if !negatable {
                return Err(self.err_at(
                    &not,
                    "`not` negates a condition in parentheses: `not (attrs.kind == \"test\")`",
                ));
            }
            return Ok(Node::Not(Box::new(self.unary()?)));
        }
        if self.peek().tok == Tok::LParen {
            let open = self.next();
            let node = self.any()?;
            if self.peek().tok != Tok::RParen {
                let next = self.peek().clone();
                return Err(if next.tok == Tok::Eof {
                    self.err_at(&open, "the parenthesis is not closed")
                } else {
                    self.err_at(&next, "expected `and`, `or` or `)`")
                });
            }
            self.next();
            return Ok(node);
        }
        self.test().map(Node::Test)
    }

    fn test(&mut self) -> Result<Test, Error> {
        let token = self.next();
        match &token.tok {
            Tok::Str(name) => {
                let negated = self.membership()?;
                if !self.is_ident("attrs") {
                    let next = self.peek().clone();
                    return Err(self.err_at(
                        &next,
                        "a string before `in` is an attribute's name, tested for in `attrs`: \
                         `\"region\" in attrs`",
                    ));
                }
                self.next();
                check_name(name).map_err(|m| Error::at(self.source, token.at, m))?;
                Ok(Test {
                    attribute: name.clone(),
                    condition: Condition::Present,
                    negated,
                })
            }
            Tok::Ident(id) if id == "attrs" => {
                let attribute = self.attribute(&token)?;
                self.condition(attribute)
            }
            _ => Err(self.err_at(
                &token,
                "expected a test of an attribute, as `attrs.region == \"eu\"`, or of whether a \
                 message has one, as `\"region\" in attrs`",
            )),
        }
    }

    /// `in`, or `not in`: whether it was negated.
    fn membership(&mut self) -> Result<bool, Error> {
        if self.is_ident("in") {
            self.next();
            return Ok(false);
        }
        if self.is_ident("not") && matches!(self.peek_at(1), Tok::Ident(id) if id == "in") {
            self.next();
            self.next();
            return Ok(true);
        }
        let next = self.peek().clone();
        Err(self.err_at(
            &next,
            "a string is compared with an attribute written first, as \
             `attrs.region == \"eu\"`; or it is an attribute's name, as `\"region\" in attrs`",
        ))
    }

    /// The attribute `attrs` at `token` refers to: `attrs.name` or
    /// `attrs["name"]`.
    fn attribute(&mut self, attrs: &Token) -> Result<String, Error> {
        let token = self.next();
        let (name, at) = match token.tok {
            Tok::Dot => match self.next() {
                Token {
                    tok: Tok::Ident(name),
                    at,
                } => (name, at),
                other => {
                    return Err(self.err_at(
                        &other,
                        "expected an attribute's name after `attrs.`; one with other \
                         characters than letters, digits and `_` is written `attrs[\"name\"]`",
                    ));
                }
            },
            Tok::LBracket => {
                let name = match self.next() {
                    Token {
                        tok: Tok::Str(name),
                        at,
                    } => (name, at),
                    other => {
                        return Err(self.err_at(
                            &other,
                            "expected an attribute's name in quotes: `attrs[\"name\"]`",
                        ));
                    }
                };
                let close = self.next();
                if close.tok != Tok::RBracket {
                    return Err(self.err_at(&close, "expected `]`"));
                }
                name
            }
            _ => {
                return Err(self.err_at(
                    attrs,
                    "`attrs` is tested by one of its attributes, as `attrs.region`, or with \
                     `\"region\" in attrs`",
                ));
            }
        };
        check_name(&name).map_err(|m| Error::at(self.source, at, m))?;
        Ok(name)
    }

    fn condition(&mut self, attribute: String) -> Result<Test, Error> {
        let token = self.next();
        let (condition, negated) = match &token.tok {
            Tok::EqEq | Tok::NotEq => {
                let value = self.value()?;
                (Condition::In(vec![value]), token.tok == Tok::NotEq)
            }
            Tok::Ident(id) if id == "in" => (Condition::In(self.list()?), false),
            Tok::Ident(id) if id == "not" && self.is_ident("in") => {
                self.next();
                (Condition::In(self.list()?), true)
            }
            Tok::Ident(id) if id == "startsWith" => (Condition::HasPrefix(self.value()?), false),
            Tok::Ident(id) if matches!(id.as_str(), "endsWith" | "contains" | "matches") => {
                return Err(self.err_at(
                    &token,
                    format!(
                        "`{id}` is not supported: GCP Pub/Sub's filters can only match the \
                         start of a value, with `startsWith`"
                    ),
                ));
            }
            _ => {
                return Err(self.err_at(
                    &token,
                    format!(
                        "expected `==`, `!=`, `in`, `not in` or `startsWith` after the \
                         attribute `{attribute}`"
                    ),
                ));
            }
        };
        Ok(Test {
            attribute,
            condition,
            negated,
        })
    }

    /// A string to compare with.
    fn value(&mut self) -> Result<String, Error> {
        let token = self.next();
        match token.tok {
            Tok::Str(value) => {
                check_value(&value).map_err(|m| Error::at(self.source, token.at, m))?;
                Ok(value)
            }
            Tok::Ident(ref id) if id == "attrs" => Err(self.err_at(
                &token,
                "an attribute is compared with a string: a filter cannot compare two attributes",
            )),
            _ => Err(self.err_at(&token, "expected a string, in quotes")),
        }
    }

    /// `[ "a", "b" ]`: one or more strings, without repeats.
    fn list(&mut self) -> Result<Vec<String>, Error> {
        let open = self.next();
        if open.tok != Tok::LBracket {
            return Err(self.err_at(&open, "expected a list of strings: `[\"a\", \"b\"]`"));
        }
        let mut values: Vec<String> = Vec::new();
        loop {
            if self.peek().tok == Tok::RBracket {
                let close = self.next();
                if values.is_empty() {
                    return Err(self.err_at(&close, "the list is empty"));
                }
                return Ok(values);
            }
            let value = self.value()?;
            if !values.contains(&value) {
                values.push(value);
            }
            let next = self.next();
            match next.tok {
                Tok::Comma => {}
                Tok::RBracket => return Ok(values),
                _ => return Err(self.err_at(&next, "expected `,` or `]`")),
            }
        }
    }
}
