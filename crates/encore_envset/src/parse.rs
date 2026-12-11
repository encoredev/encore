use std::fmt;

use crate::{CloudProvider, EnvType, Expr};

/// A parse error in an envset expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub pos: usize,
}

impl ParseError {
    fn new(pos: usize, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            pos,
        }
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TokenKind {
    Pipe,
    Comma,
    Amp,
    Tilde,
    LParen,
    RParen,
    Colon,
    Word(String),
    Str(String),
    Eof,
}

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    pos: usize,
}

struct Lexer<'a> {
    input: &'a str,
    pos: usize,
}

impl<'a> Lexer<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, pos: 0 }
    }

    fn rest(&self) -> &'a str {
        &self.input[self.pos..]
    }

    fn next_token(&mut self) -> Result<Token, ParseError> {
        while let Some(c) = self.rest().chars().next() {
            if c.is_whitespace() {
                self.pos += c.len_utf8();
            } else {
                break;
            }
        }
        let pos = self.pos;
        let Some(c) = self.rest().chars().next() else {
            return Ok(Token {
                kind: TokenKind::Eof,
                pos,
            });
        };
        let single = match c {
            '|' => Some(TokenKind::Pipe),
            ',' => Some(TokenKind::Comma),
            '&' => Some(TokenKind::Amp),
            '~' => Some(TokenKind::Tilde),
            '(' => Some(TokenKind::LParen),
            ')' => Some(TokenKind::RParen),
            ':' => Some(TokenKind::Colon),
            _ => None,
        };
        if let Some(kind) = single {
            self.pos += 1;
            return Ok(Token { kind, pos });
        }
        if c == '"' || c == '\'' {
            let quote = c;
            self.pos += 1;
            let mut value = String::new();
            let mut closed = false;
            while let Some(ch) = self.rest().chars().next() {
                self.pos += ch.len_utf8();
                if ch == quote {
                    closed = true;
                    break;
                }
                if ch == '\\' {
                    let Some(escaped) = self.rest().chars().next() else {
                        return Err(ParseError::new(
                            pos,
                            "unterminated escape in string literal",
                        ));
                    };
                    self.pos += escaped.len_utf8();
                    match escaped {
                        '\\' | '"' | '\'' => value.push(escaped),
                        other => {
                            return Err(ParseError::new(
                                self.pos - escaped.len_utf8(),
                                format!("unsupported escape sequence '\\{other}'"),
                            ));
                        }
                    }
                } else {
                    value.push(ch);
                }
            }
            if !closed {
                return Err(ParseError::new(pos, "unterminated string literal"));
            }
            return Ok(Token {
                kind: TokenKind::Str(value),
                pos,
            });
        }
        if is_word_char(c) {
            let start = self.pos;
            while let Some(ch) = self.rest().chars().next() {
                if is_word_char(ch) {
                    self.pos += ch.len_utf8();
                } else {
                    break;
                }
            }
            return Ok(Token {
                kind: TokenKind::Word(self.input[start..self.pos].to_string()),
                pos,
            });
        }
        Err(ParseError::new(pos, format!("unexpected character {c:?}")))
    }
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

pub(crate) fn parse(input: &str) -> Result<Expr, ParseError> {
    let mut parser = Parser::new(input)?;
    parser.parse_all()
}

struct Parser<'a> {
    lex: Lexer<'a>,
    cur: Token,
    paren_depth: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Result<Self, ParseError> {
        let mut lex = Lexer::new(input);
        let cur = lex.next_token()?;
        Ok(Self {
            lex,
            cur,
            paren_depth: 0,
        })
    }

    fn advance(&mut self) -> Result<Token, ParseError> {
        let next = self.lex.next_token()?;
        Ok(std::mem::replace(&mut self.cur, next))
    }

    fn parse_all(&mut self) -> Result<Expr, ParseError> {
        if self.cur.kind == TokenKind::Eof {
            return Err(ParseError::new(
                0,
                "environment set expression cannot be empty",
            ));
        }
        let expr = self.parse_union()?;
        if self.cur.kind != TokenKind::Eof {
            return Err(ParseError::new(
                self.cur.pos,
                format!("unexpected token {}", describe(&self.cur.kind)),
            ));
        }
        Ok(expr)
    }

    /// `union = intersect { ("|" | ",") intersect }`
    fn parse_union(&mut self) -> Result<Expr, ParseError> {
        let first = self.parse_intersect()?;
        let mut items = Vec::new();
        while self.cur.kind == TokenKind::Pipe
            || (self.cur.kind == TokenKind::Comma && self.paren_depth == 0)
        {
            if items.is_empty() {
                push_union(&mut items, first.clone());
            }
            self.advance()?;
            let rhs = self.parse_intersect()?;
            push_union(&mut items, rhs);
        }
        if items.is_empty() {
            Ok(first)
        } else {
            Ok(Expr::Union(items))
        }
    }

    /// `intersect = diff { "&" diff }`
    fn parse_intersect(&mut self) -> Result<Expr, ParseError> {
        let first = self.parse_diff()?;
        let mut items = Vec::new();
        while self.cur.kind == TokenKind::Amp {
            if items.is_empty() {
                push_intersect(&mut items, first.clone());
            }
            self.advance()?;
            let rhs = self.parse_diff()?;
            push_intersect(&mut items, rhs);
        }
        if items.is_empty() {
            Ok(first)
        } else {
            Ok(Expr::Intersect(items))
        }
    }

    /// `diff = prefix { "~" prefix }`
    fn parse_diff(&mut self) -> Result<Expr, ParseError> {
        let mut expr = self.parse_prefix()?;
        while self.cur.kind == TokenKind::Tilde {
            self.advance()?;
            let rhs = self.parse_prefix()?;
            expr = Expr::Diff(Box::new(expr), Box::new(rhs));
        }
        Ok(expr)
    }

    /// `prefix = "~" prefix | primary`
    fn parse_prefix(&mut self) -> Result<Expr, ParseError> {
        if self.cur.kind == TokenKind::Tilde {
            self.advance()?;
            let inner = self.parse_prefix()?;
            return Ok(Expr::Complement(Box::new(inner)));
        }
        self.parse_primary()
    }

    /// `primary = "(" union ")" | func_call | keyword`
    fn parse_primary(&mut self) -> Result<Expr, ParseError> {
        match &self.cur.kind {
            TokenKind::LParen => {
                let open_pos = self.cur.pos;
                self.advance()?;
                self.paren_depth += 1;
                let expr = self.parse_union()?;
                self.paren_depth -= 1;
                if self.cur.kind != TokenKind::RParen {
                    return Err(ParseError::new(
                        open_pos,
                        "unclosed '(' in environment set expression",
                    ));
                }
                self.advance()?;
                Ok(expr)
            }
            TokenKind::Word(_) => {
                let tok = self.advance()?;
                let TokenKind::Word(name) = tok.kind else {
                    unreachable!();
                };
                if self.cur.kind == TokenKind::LParen {
                    self.parse_func_call(&name, tok.pos)
                } else {
                    parse_bare_keyword(&name, tok.pos)
                }
            }
            TokenKind::Eof => Err(ParseError::new(
                self.cur.pos,
                "expected an environment selector before end of expression",
            )),
            other => Err(ParseError::new(
                self.cur.pos,
                format!(
                    "unexpected {} where an environment selector was expected",
                    describe(other)
                ),
            )),
        }
    }

    fn parse_func_call(&mut self, func: &str, func_pos: usize) -> Result<Expr, ParseError> {
        // Consume '('
        self.advance()?;
        self.paren_depth += 1;
        let result = match func {
            "all" => {
                self.expect_no_args(func)?;
                Ok(Expr::All)
            }
            "none" => {
                self.expect_no_args(func)?;
                Ok(Expr::None)
            }
            "deployed" => {
                self.expect_no_args(func)?;
                Ok(deployed_expr())
            }
            "type" => self.parse_arg_list(func, func_pos, |p| {
                let (word, pos) = p.expect_word_or_str("an environment type")?;
                let ty = parse_env_type(&word, pos)?;
                Ok(Expr::Type(ty))
            }),
            "cloud" => self.parse_arg_list(func, func_pos, |p| {
                let (word, pos) = p.expect_word_or_str("a cloud provider")?;
                let provider = CloudProvider::parse(&word).ok_or_else(|| {
                    ParseError::new(
                        pos,
                        format!(
                            "unknown cloud provider {word:?}; expected one of: aws, gcp, azure, encore, local"
                        ),
                    )
                })?;
                Ok(Expr::Cloud(provider))
            }),
            "name" => self.parse_arg_list(func, func_pos, |p| p.parse_string_or_glob(true)),
            "region" => self.parse_arg_list(func, func_pos, |p| p.parse_string_or_glob(false)),
            other => Err(ParseError::new(
                func_pos,
                format!(
                    "unknown environment selector `{other}(...)`; expected one of: \
                     type(...), name(...), cloud(...), region(...), all(), none(), deployed()"
                ),
            )),
        };
        self.paren_depth -= 1;
        let expr = result?;
        if self.cur.kind != TokenKind::RParen {
            return Err(ParseError::new(
                self.cur.pos,
                format!("expected ')' after `{func}(...)`"),
            ));
        }
        self.advance()?;
        Ok(expr)
    }

    fn expect_no_args(&self, func: &str) -> Result<(), ParseError> {
        if self.cur.kind != TokenKind::RParen {
            return Err(ParseError::new(
                self.cur.pos,
                format!("`{func}()` takes no arguments"),
            ));
        }
        Ok(())
    }

    fn parse_arg_list(
        &mut self,
        func: &str,
        func_pos: usize,
        mut parse_one: impl FnMut(&mut Self) -> Result<Expr, ParseError>,
    ) -> Result<Expr, ParseError> {
        if self.cur.kind == TokenKind::RParen {
            return Err(ParseError::new(
                func_pos,
                format!("`{func}(...)` requires at least one argument"),
            ));
        }
        let mut items = Vec::new();
        loop {
            items.push(parse_one(self)?);
            if self.cur.kind == TokenKind::Comma {
                self.advance()?;
                // Allow a trailing comma before ')'? Refuse to stay strict and clear.
                if self.cur.kind == TokenKind::RParen {
                    return Err(ParseError::new(
                        self.cur.pos,
                        format!("unexpected trailing comma in `{func}(...)`"),
                    ));
                }
            } else {
                break;
            }
        }
        if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(Expr::Union(items))
        }
    }

    fn expect_word_or_str(&mut self, what: &str) -> Result<(String, usize), ParseError> {
        let tok = self.advance()?;
        match tok.kind {
            TokenKind::Word(s) | TokenKind::Str(s) => Ok((s, tok.pos)),
            other => Err(ParseError::new(
                tok.pos,
                format!("expected {what}, found {}", describe(&other)),
            )),
        }
    }

    /// Parses either `glob:"pattern"`, a quoted string, or a bare word.
    fn parse_string_or_glob(&mut self, is_name: bool) -> Result<Expr, ParseError> {
        let what = if is_name {
            "an environment name"
        } else {
            "a region"
        };
        let tok = self.advance()?;
        match tok.kind {
            TokenKind::Word(word) if word == "glob" && self.cur.kind == TokenKind::Colon => {
                self.advance()?; // consume ':'
                let (pattern, pat_pos) = self.expect_word_or_str("a glob pattern")?;
                if pattern.is_empty() {
                    return Err(ParseError::new(pat_pos, "glob pattern cannot be empty"));
                }
                Ok(if is_name {
                    Expr::NameGlob(pattern)
                } else {
                    Expr::RegionGlob(pattern)
                })
            }
            TokenKind::Word(s) | TokenKind::Str(s) => {
                if s.is_empty() {
                    return Err(ParseError::new(tok.pos, format!("{what} cannot be empty")));
                }
                Ok(if is_name {
                    Expr::Name(s)
                } else {
                    Expr::Region(s)
                })
            }
            other => Err(ParseError::new(
                tok.pos,
                format!("expected {what}, found {}", describe(&other)),
            )),
        }
    }
}

fn parse_env_type(word: &str, pos: usize) -> Result<EnvType, ParseError> {
    if let Some(ty) = EnvType::parse(word) {
        return Ok(ty);
    }
    let hint = match word.to_ascii_lowercase().as_str() {
        "prod" => "; did you mean \"production\"?",
        "dev" | "persistent" => "; did you mean \"development\"?",
        "pr" | "ephemeral" => "; did you mean \"preview\"?",
        _ => "; expected one of: production, development, preview, local, test",
    };
    Err(ParseError::new(
        pos,
        format!("unknown environment type {word:?}{hint}"),
    ))
}

fn parse_bare_keyword(word: &str, pos: usize) -> Result<Expr, ParseError> {
    if let Some(ty) = EnvType::parse(word) {
        return Ok(Expr::Type(ty));
    }
    match word {
        "all" => return Ok(Expr::All),
        "none" => return Ok(Expr::None),
        "deployed" => return Ok(deployed_expr()),
        _ => {}
    }
    if let Some(provider) = CloudProvider::parse(word) {
        return Err(ParseError::new(
            pos,
            format!("unknown environment selector {word:?}; did you mean \"cloud({provider})\"?"),
        ));
    }
    let hint = match word.to_ascii_lowercase().as_str() {
        "prod" => "; did you mean \"production\"?".to_string(),
        "dev" | "persistent" => "; did you mean \"development\"?".to_string(),
        "pr" | "ephemeral" => "; did you mean \"preview\"?".to_string(),
        _ => format!(
            "; use name({word}) to match an environment by name, or one of: \
             production, development, preview, local, test, deployed, all, none"
        ),
    };
    Err(ParseError::new(
        pos,
        format!("unknown environment selector {word:?}{hint}"),
    ))
}

fn deployed_expr() -> Expr {
    Expr::Union(EnvType::DEPLOYED.into_iter().map(Expr::Type).collect())
}

fn push_union(items: &mut Vec<Expr>, expr: Expr) {
    match expr {
        Expr::Union(nested) => items.extend(nested),
        other => items.push(other),
    }
}

fn push_intersect(items: &mut Vec<Expr>, expr: Expr) {
    match expr {
        Expr::Intersect(nested) => items.extend(nested),
        other => items.push(other),
    }
}

fn describe(kind: &TokenKind) -> String {
    match kind {
        TokenKind::Pipe => "'|'".to_string(),
        TokenKind::Comma => "','".to_string(),
        TokenKind::Amp => "'&'".to_string(),
        TokenKind::Tilde => "'~'".to_string(),
        TokenKind::LParen => "'('".to_string(),
        TokenKind::RParen => "')'".to_string(),
        TokenKind::Colon => "':'".to_string(),
        TokenKind::Word(w) => format!("{w:?}"),
        TokenKind::Str(s) => format!("{s:?}"),
        TokenKind::Eof => "end of expression".to_string(),
    }
}
