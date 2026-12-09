//! A precedence-climbing parser for svcset expressions.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use super::Error;
use super::ast::Expr;
use super::lexer::Lexer;
use super::token::{Token, TokenKind};

pub(super) struct Parser<'a> {
    lex: Lexer<'a>,
    cur: Token,
    /// Tracks nesting depth for comma disambiguation.
    paren_depth: i32,
    /// Alias name → raw expression.
    aliases: &'a HashMap<String, String>,
    /// Cycle detection for alias expansion, shared across nested parsers.
    expanding: &'a RefCell<HashSet<String>>,
}

impl<'a> Parser<'a> {
    pub(super) fn new(
        input: &'a str,
        aliases: &'a HashMap<String, String>,
        expanding: &'a RefCell<HashSet<String>>,
    ) -> Self {
        let mut lex = Lexer::new(input);
        let cur = lex.next_token();
        Parser {
            lex,
            cur,
            paren_depth: 0,
            aliases,
            expanding,
        }
    }

    /// Consumes the current token and reads the next one.
    fn advance(&mut self) {
        self.cur = self.lex.next_token();
    }

    /// Consumes the current token if it matches `kind`, else returns an error.
    fn expect(&mut self, kind: TokenKind) -> Result<(), Error> {
        if self.cur.kind != kind {
            return Err(Error::Expected {
                pos: self.cur.pos,
                expected: kind,
                got: self.cur.kind,
            });
        }
        self.advance();
        Ok(())
    }

    /// Parses the full expression and expects EOF.
    pub(super) fn parse(&mut self) -> Result<Expr, Error> {
        if self.cur.kind == TokenKind::Eof {
            return Err(Error::Empty);
        }

        let expr = self.parse_union()?;

        if self.cur.kind != TokenKind::Eof {
            return Err(Error::UnexpectedToken {
                pos: self.cur.pos,
                token: self.cur.kind,
            });
        }
        Ok(expr)
    }

    /// Prec 1 — `union = intersect { ("|" | ",") intersect }`.
    ///
    /// Comma is treated as union only outside a function call's argument list.
    fn parse_union(&mut self) -> Result<Expr, Error> {
        let mut left = self.parse_intersect()?;
        loop {
            let is_comma_union = self.cur.kind == TokenKind::Comma && self.paren_depth == 0;
            if self.cur.kind == TokenKind::Pipe || is_comma_union {
                let pos = self.cur.pos;
                self.advance();
                let right = self.parse_intersect()?;
                left = Expr::Union {
                    left: Box::new(left),
                    right: Box::new(right),
                    pos,
                };
            } else {
                break;
            }
        }
        Ok(left)
    }

    /// Prec 2 — `intersect = complement { ("&" | "~") complement }`.
    fn parse_intersect(&mut self) -> Result<Expr, Error> {
        let mut left = self.parse_complement()?;
        loop {
            match self.cur.kind {
                TokenKind::Ampersand => {
                    let pos = self.cur.pos;
                    self.advance();
                    let right = self.parse_complement()?;
                    left = Expr::Intersect {
                        left: Box::new(left),
                        right: Box::new(right),
                        pos,
                    };
                }
                // Infix tilde is set difference.
                TokenKind::Tilde => {
                    let pos = self.cur.pos;
                    self.advance();
                    let right = self.parse_complement()?;
                    left = Expr::Diff {
                        left: Box::new(left),
                        right: Box::new(right),
                        pos,
                    };
                }
                _ => break,
            }
        }
        Ok(left)
    }

    /// Prec 3 — `complement = "~" complement | dep`.
    fn parse_complement(&mut self) -> Result<Expr, Error> {
        if self.cur.kind == TokenKind::Tilde {
            let pos = self.cur.pos;
            self.advance();
            let operand = self.parse_complement()?;
            return Ok(Expr::Complement {
                operand: Box::new(operand),
                pos,
            });
        }
        self.parse_dep()
    }

    /// Prec 4 — handles prefix `::` and postfix `::`, `+`, `-`.
    fn parse_dep(&mut self) -> Result<Expr, Error> {
        // Prefix :: (transitive reverse deps).
        if self.cur.kind == TokenKind::ColonColon {
            let pos = self.cur.pos;
            self.advance();
            let operand = self.parse_primary()?;
            return Ok(Expr::TransitiveRDeps {
                operand: Box::new(operand),
                pos,
            });
        }

        let mut primary = self.parse_primary()?;

        loop {
            match self.cur.kind {
                TokenKind::ColonColon => {
                    let pos = self.cur.pos;
                    self.advance();
                    // Infix form `x :: y` desugars to `(x::) & (::y)`.
                    if self.is_primary_start() {
                        let right = self.parse_primary()?;
                        let primary_pos = primary.pos();
                        let lhs = Expr::TransitiveDeps {
                            operand: Box::new(primary),
                            pos: primary_pos,
                        };
                        let rhs = Expr::TransitiveRDeps {
                            operand: Box::new(right),
                            pos,
                        };
                        return Ok(Expr::Intersect {
                            left: Box::new(lhs),
                            right: Box::new(rhs),
                            pos,
                        });
                    }
                    // Postfix `x::`.
                    primary = Expr::TransitiveDeps {
                        operand: Box::new(primary),
                        pos,
                    };
                }
                TokenKind::Plus => {
                    let pos = self.cur.pos;
                    self.advance();
                    primary = Expr::DirectDeps {
                        operand: Box::new(primary),
                        pos,
                    };
                }
                TokenKind::Minus => {
                    let pos = self.cur.pos;
                    self.advance();
                    primary = Expr::DirectRDeps {
                        operand: Box::new(primary),
                        pos,
                    };
                }
                _ => return Ok(primary),
            }
        }
    }

    /// Reports whether the current token can start a primary expression. Used
    /// to distinguish postfix `x::` from infix `x::y`.
    fn is_primary_start(&self) -> bool {
        matches!(
            self.cur.kind,
            TokenKind::Ident | TokenKind::String | TokenKind::LParen
        )
    }

    /// Prec 5 — atoms.
    fn parse_primary(&mut self) -> Result<Expr, Error> {
        match self.cur.kind {
            TokenKind::LParen => self.parse_grouped(),
            TokenKind::Ident => self.parse_ident_primary(),
            TokenKind::String => {
                let tok = self.cur.clone();
                self.advance();
                Ok(Expr::Name {
                    name: tok.value,
                    pos: tok.pos,
                })
            }
            _ => Err(Error::UnexpectedToken {
                pos: self.cur.pos,
                token: self.cur.kind,
            }),
        }
    }

    /// `"(" union ")"`.
    fn parse_grouped(&mut self) -> Result<Expr, Error> {
        self.advance(); // skip "("
        self.paren_depth += 1;

        let expr = self.parse_union()?;

        self.paren_depth -= 1;
        self.expect(TokenKind::RParen)?;
        Ok(expr)
    }

    /// Handles an ident followed by `(` (function call), `:` (pattern), or
    /// otherwise a bare name (possibly expanded from an alias).
    fn parse_ident_primary(&mut self) -> Result<Expr, Error> {
        let ident = self.cur.clone();
        self.advance();

        match self.cur.kind {
            TokenKind::LParen => self.parse_func_call(ident),
            TokenKind::Colon => self.parse_pattern(ident),
            _ => {
                if let Some(alias_def) = self.aliases.get(&ident.value) {
                    if self.expanding.borrow().contains(&ident.value) {
                        return Err(Error::CircularAlias {
                            pos: ident.pos,
                            name: ident.value,
                        });
                    }
                    self.expanding.borrow_mut().insert(ident.value.clone());
                    let result = {
                        let mut sub = Parser::new(alias_def, self.aliases, self.expanding);
                        sub.parse()
                    };
                    self.expanding.borrow_mut().remove(&ident.value);
                    return match result {
                        Ok(expr) => Ok(expr),
                        Err(e) => Err(Error::InAlias {
                            pos: ident.pos,
                            name: ident.value,
                            source: Box::new(e),
                        }),
                    };
                }
                Ok(Expr::Name {
                    name: ident.value,
                    pos: ident.pos,
                })
            }
        }
    }

    /// `name "(" [arg_list] ")"`.
    fn parse_func_call(&mut self, name: Token) -> Result<Expr, Error> {
        self.advance(); // skip "("
        self.paren_depth += 1;

        let mut args = Vec::new();
        if self.cur.kind != TokenKind::RParen {
            loop {
                let arg = self.parse_union()?;
                args.push(arg);

                if self.cur.kind != TokenKind::Comma {
                    break;
                }
                self.advance(); // skip ","
            }
        }

        self.paren_depth -= 1;
        if self.cur.kind != TokenKind::RParen {
            return Err(Error::UnclosedFuncCall {
                pos: self.cur.pos,
                name: name.value,
            });
        }
        self.advance();
        Ok(Expr::FuncCall {
            name: name.value,
            args,
            pos: name.pos,
        })
    }

    /// `prefix ":" quoted_string`.
    fn parse_pattern(&mut self, prefix: Token) -> Result<Expr, Error> {
        self.advance(); // skip ":"

        if self.cur.kind != TokenKind::String {
            return Err(Error::ExpectedPatternString {
                pos: self.cur.pos,
                prefix: prefix.value,
            });
        }
        let pattern = self.cur.clone();
        self.advance();
        Ok(Expr::Pattern {
            prefix: prefix.value,
            pattern: pattern.value,
            pos: prefix.pos,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::parse;
    use super::*;

    fn name(n: &str, pos: usize) -> Expr {
        Expr::Name {
            name: n.to_string(),
            pos,
        }
    }

    fn no_aliases() -> HashMap<String, String> {
        HashMap::new()
    }

    fn aliases(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn parse_cases() {
        let cases: Vec<(&str, Expr)> = vec![
            ("users", name("users", 0)),
            (r#""users""#, name("users", 0)),
            (
                "users | billing",
                Expr::Union {
                    left: Box::new(name("users", 0)),
                    right: Box::new(name("billing", 8)),
                    pos: 6,
                },
            ),
            (
                "users, billing",
                Expr::Union {
                    left: Box::new(name("users", 0)),
                    right: Box::new(name("billing", 7)),
                    pos: 5,
                },
            ),
            (
                "users & billing",
                Expr::Intersect {
                    left: Box::new(name("users", 0)),
                    right: Box::new(name("billing", 8)),
                    pos: 6,
                },
            ),
            (
                "users ~ billing",
                Expr::Diff {
                    left: Box::new(name("users", 0)),
                    right: Box::new(name("billing", 8)),
                    pos: 6,
                },
            ),
            (
                "~users",
                Expr::Complement {
                    operand: Box::new(name("users", 1)),
                    pos: 0,
                },
            ),
            (
                "users::",
                Expr::TransitiveDeps {
                    operand: Box::new(name("users", 0)),
                    pos: 5,
                },
            ),
            (
                "::users",
                Expr::TransitiveRDeps {
                    operand: Box::new(name("users", 2)),
                    pos: 0,
                },
            ),
            (
                "billing::users",
                Expr::Intersect {
                    left: Box::new(Expr::TransitiveDeps {
                        operand: Box::new(name("billing", 0)),
                        pos: 0,
                    }),
                    right: Box::new(Expr::TransitiveRDeps {
                        operand: Box::new(name("users", 9)),
                        pos: 7,
                    }),
                    pos: 7,
                },
            ),
            (
                "users+",
                Expr::DirectDeps {
                    operand: Box::new(name("users", 0)),
                    pos: 5,
                },
            ),
            (
                "users-",
                Expr::DirectRDeps {
                    operand: Box::new(name("users", 0)),
                    pos: 5,
                },
            ),
            (
                "my-service-",
                Expr::DirectRDeps {
                    operand: Box::new(name("my-service", 0)),
                    pos: 10,
                },
            ),
            (
                "all()",
                Expr::FuncCall {
                    name: "all".to_string(),
                    args: vec![],
                    pos: 0,
                },
            ),
            (
                "has(db)",
                Expr::FuncCall {
                    name: "has".to_string(),
                    args: vec![name("db", 4)],
                    pos: 0,
                },
            ),
            (
                "lang(gw1, gw2)",
                Expr::FuncCall {
                    name: "lang".to_string(),
                    args: vec![name("gw1", 5), name("gw2", 10)],
                    pos: 0,
                },
            ),
            (
                r#"glob:"user-*""#,
                Expr::Pattern {
                    prefix: "glob".to_string(),
                    pattern: "user-*".to_string(),
                    pos: 0,
                },
            ),
            (
                "(users | billing)",
                Expr::Union {
                    left: Box::new(name("users", 1)),
                    right: Box::new(name("billing", 9)),
                    pos: 7,
                },
            ),
            (
                "a | b & c",
                Expr::Union {
                    left: Box::new(name("a", 0)),
                    right: Box::new(Expr::Intersect {
                        left: Box::new(name("b", 4)),
                        right: Box::new(name("c", 8)),
                        pos: 6,
                    }),
                    pos: 2,
                },
            ),
            (
                "~a | b",
                Expr::Union {
                    left: Box::new(Expr::Complement {
                        operand: Box::new(name("a", 1)),
                        pos: 0,
                    }),
                    right: Box::new(name("b", 5)),
                    pos: 3,
                },
            ),
            (
                "~users::",
                Expr::Complement {
                    operand: Box::new(Expr::TransitiveDeps {
                        operand: Box::new(name("users", 1)),
                        pos: 6,
                    }),
                    pos: 0,
                },
            ),
            (
                r#"billing:: ~ glob:"test-*""#,
                Expr::Diff {
                    left: Box::new(Expr::TransitiveDeps {
                        operand: Box::new(name("billing", 0)),
                        pos: 7,
                    }),
                    right: Box::new(Expr::Pattern {
                        prefix: "glob".to_string(),
                        pattern: "test-*".to_string(),
                        pos: 12,
                    }),
                    pos: 10,
                },
            ),
            (
                "all():: & has(db)",
                Expr::Intersect {
                    left: Box::new(Expr::TransitiveDeps {
                        operand: Box::new(Expr::FuncCall {
                            name: "all".to_string(),
                            args: vec![],
                            pos: 0,
                        }),
                        pos: 5,
                    }),
                    right: Box::new(Expr::FuncCall {
                        name: "has".to_string(),
                        args: vec![name("db", 14)],
                        pos: 10,
                    }),
                    pos: 8,
                },
            ),
            (
                "a | b | c",
                Expr::Union {
                    left: Box::new(Expr::Union {
                        left: Box::new(name("a", 0)),
                        right: Box::new(name("b", 4)),
                        pos: 2,
                    }),
                    right: Box::new(name("c", 8)),
                    pos: 6,
                },
            ),
            (
                "users | users+",
                Expr::Union {
                    left: Box::new(name("users", 0)),
                    right: Box::new(Expr::DirectDeps {
                        operand: Box::new(name("users", 8)),
                        pos: 13,
                    }),
                    pos: 6,
                },
            ),
            (
                "~users+",
                Expr::Complement {
                    operand: Box::new(Expr::DirectDeps {
                        operand: Box::new(name("users", 1)),
                        pos: 6,
                    }),
                    pos: 0,
                },
            ),
            (
                "~~users",
                Expr::Complement {
                    operand: Box::new(Expr::Complement {
                        operand: Box::new(name("users", 2)),
                        pos: 1,
                    }),
                    pos: 0,
                },
            ),
        ];

        for (input, want) in cases {
            let got =
                parse(input, &no_aliases()).unwrap_or_else(|e| panic!("parse({input:?}): {e}"));
            assert_eq!(got, want, "input: {input:?}");
        }
    }

    #[test]
    fn parse_errors() {
        let cases = [
            ("", "empty expression"),
            (")", "unexpected token"),
            ("(users", "expected )"),
            ("glob:foo", "expected quoted string"),
        ];
        for (input, want) in cases {
            let err =
                parse(input, &no_aliases()).expect_err(&format!("expected error for {input:?}"));
            let msg = err.to_string();
            assert!(
                msg.contains(want),
                "input {input:?}: error {msg:?} does not contain {want:?}"
            );
        }
    }

    #[test]
    fn parse_alias_cases() {
        // basic alias substitution
        assert_eq!(
            parse("core", &aliases(&[("core", "users | billing")])).unwrap(),
            Expr::Union {
                left: Box::new(name("users", 0)),
                right: Box::new(name("billing", 8)),
                pos: 6,
            }
        );

        // alias in a larger expression
        assert_eq!(
            parse("core & has(db)", &aliases(&[("core", "users | billing")])).unwrap(),
            Expr::Intersect {
                left: Box::new(Expr::Union {
                    left: Box::new(name("users", 0)),
                    right: Box::new(name("billing", 8)),
                    pos: 6,
                }),
                right: Box::new(Expr::FuncCall {
                    name: "has".to_string(),
                    args: vec![name("db", 11)],
                    pos: 7,
                }),
                pos: 5,
            }
        );

        // transitive alias expansion
        assert_eq!(
            parse(
                "everything",
                &aliases(&[
                    ("everything", "core | extras"),
                    ("core", "users | billing"),
                    ("extras", "analytics"),
                ]),
            )
            .unwrap(),
            Expr::Union {
                left: Box::new(Expr::Union {
                    left: Box::new(name("users", 0)),
                    right: Box::new(name("billing", 8)),
                    pos: 6,
                }),
                right: Box::new(name("analytics", 0)),
                pos: 5,
            }
        );

        // non-alias name unchanged
        assert_eq!(
            parse("users", &aliases(&[("core", "users | billing")])).unwrap(),
            name("users", 0)
        );

        // alias not expanded when used as a function call
        assert_eq!(
            parse("core()", &aliases(&[("core", "users")])).unwrap(),
            Expr::FuncCall {
                name: "core".to_string(),
                args: vec![],
                pos: 0,
            }
        );
    }

    #[test]
    fn parse_alias_cycles() {
        let err = parse("a", &aliases(&[("a", "b"), ("b", "a")])).unwrap_err();
        assert!(err.to_string().contains("circular alias"));

        let err = parse("x", &aliases(&[("x", "x")])).unwrap_err();
        assert!(err.to_string().contains("circular alias"));
    }
}
