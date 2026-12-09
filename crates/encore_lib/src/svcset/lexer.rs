//! Tokenizer for svcset expressions.

use super::token::{Token, TokenKind};

/// Scans an svcset expression string and produces tokens.
///
/// Positions are byte offsets. The svcset grammar is ASCII, so the lexer
/// operates directly on the input bytes.
pub struct Lexer<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Lexer<'a> {
    pub fn new(input: &'a str) -> Self {
        Lexer {
            input: input.as_bytes(),
            pos: 0,
        }
    }

    fn simple(&self, kind: TokenKind, pos: usize) -> Token {
        Token {
            kind,
            value: String::new(),
            pos,
        }
    }

    /// Returns the next token from the input.
    pub fn next_token(&mut self) -> Token {
        self.skip_whitespace();

        if self.pos >= self.input.len() {
            return self.simple(TokenKind::Eof, self.pos);
        }

        let start = self.pos;
        let ch = self.input[self.pos];

        match ch {
            b'(' => {
                self.pos += 1;
                self.simple(TokenKind::LParen, start)
            }
            b')' => {
                self.pos += 1;
                self.simple(TokenKind::RParen, start)
            }
            b'|' => {
                self.pos += 1;
                self.simple(TokenKind::Pipe, start)
            }
            b',' => {
                self.pos += 1;
                self.simple(TokenKind::Comma, start)
            }
            b'&' => {
                self.pos += 1;
                self.simple(TokenKind::Ampersand, start)
            }
            b'~' => {
                self.pos += 1;
                self.simple(TokenKind::Tilde, start)
            }
            b'+' => {
                self.pos += 1;
                self.simple(TokenKind::Plus, start)
            }
            // A standalone '-' is the direct-rdeps operator. Hyphens within
            // identifiers (e.g. "my-service") are handled in `scan_ident`.
            b'-' => {
                self.pos += 1;
                self.simple(TokenKind::Minus, start)
            }
            b':' => {
                self.pos += 1;
                if self.pos < self.input.len() && self.input[self.pos] == b':' {
                    self.pos += 1;
                    self.simple(TokenKind::ColonColon, start)
                } else {
                    self.simple(TokenKind::Colon, start)
                }
            }
            b'"' => self.scan_string(),
            _ if is_ident_start(ch) => self.scan_ident(),
            _ => {
                self.pos += 1;
                Token {
                    kind: TokenKind::Illegal,
                    value: (ch as char).to_string(),
                    pos: start,
                }
            }
        }
    }

    /// Scans a double-quoted string literal. The opening `"` has been
    /// identified but not consumed.
    fn scan_string(&mut self) -> Token {
        let start = self.pos;
        self.pos += 1; // skip opening quote

        let mut buf: Vec<u8> = Vec::new();
        while self.pos < self.input.len() {
            let ch = self.input[self.pos];
            if ch == b'\\' && self.pos + 1 < self.input.len() {
                let next = self.input[self.pos + 1];
                if next == b'"' || next == b'\\' {
                    buf.push(next);
                    self.pos += 2;
                    continue;
                }
            }
            if ch == b'"' {
                self.pos += 1; // skip closing quote
                return Token {
                    kind: TokenKind::String,
                    value: String::from_utf8_lossy(&buf).into_owned(),
                    pos: start,
                };
            }
            buf.push(ch);
            self.pos += 1;
        }

        // Unterminated string.
        Token {
            kind: TokenKind::Illegal,
            value: format!("unterminated string starting at position {start}"),
            pos: start,
        }
    }

    /// Scans an identifier: `[a-z_][a-z0-9_-]*`.
    ///
    /// Hyphens are allowed within identifiers (e.g. "my-service") but a trailing
    /// hyphen not followed by another ident character is treated as the
    /// direct-rdeps operator, not part of the name:
    ///   - "my-service" → ident "my-service"
    ///   - "billing-"   → ident "billing" + operator "-"
    fn scan_ident(&mut self) -> Token {
        let start = self.pos;
        self.pos += 1; // skip first char (already validated as ident start)

        while self.pos < self.input.len() && is_ident_continue(self.input[self.pos]) {
            self.pos += 1;
        }

        // A trailing '-' is part of the identifier only if followed by another
        // ident char; otherwise back up so it is lexed as the '-' operator.
        while self.pos > start + 1 && self.input[self.pos - 1] == b'-' {
            self.pos -= 1;
        }

        let value = String::from_utf8_lossy(&self.input[start..self.pos]).into_owned();
        Token {
            kind: TokenKind::Ident,
            value,
            pos: start,
        }
    }

    fn skip_whitespace(&mut self) {
        while self.pos < self.input.len() {
            match self.input[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    /// Returns the next token without consuming it.
    #[allow(dead_code)]
    pub fn peek(&mut self) -> Token {
        let saved = self.pos;
        let tok = self.next_token();
        self.pos = saved;
        tok
    }
}

fn is_ident_start(ch: u8) -> bool {
    ch.is_ascii_lowercase() || ch == b'_'
}

fn is_ident_continue(ch: u8) -> bool {
    ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == b'_' || ch == b'-'
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A token without a literal value (operators, delimiters, EOF).
    fn t(kind: TokenKind, pos: usize) -> Token {
        Token {
            kind,
            value: String::new(),
            pos,
        }
    }

    /// A token with a literal value (idents, strings).
    fn tv(kind: TokenKind, value: &str, pos: usize) -> Token {
        Token {
            kind,
            value: value.to_string(),
            pos,
        }
    }

    fn lex(input: &str) -> Vec<Token> {
        let mut l = Lexer::new(input);
        let mut got = Vec::new();
        loop {
            let tok = l.next_token();
            let is_eof = tok.kind == TokenKind::Eof;
            got.push(tok);
            if is_eof {
                break;
            }
        }
        got
    }

    #[test]
    fn empty() {
        assert_eq!(lex(""), vec![t(TokenKind::Eof, 0)]);
    }

    #[test]
    fn bare_name() {
        assert_eq!(
            lex("users"),
            vec![tv(TokenKind::Ident, "users", 0), t(TokenKind::Eof, 5)]
        );
    }

    #[test]
    fn name_with_hyphen() {
        assert_eq!(
            lex("user-service"),
            vec![
                tv(TokenKind::Ident, "user-service", 0),
                t(TokenKind::Eof, 12)
            ]
        );
    }

    #[test]
    fn name_with_underscore() {
        assert_eq!(
            lex("_my_svc"),
            vec![tv(TokenKind::Ident, "_my_svc", 0), t(TokenKind::Eof, 7)]
        );
    }

    #[test]
    fn quoted_string() {
        assert_eq!(
            lex(r#""hello""#),
            vec![tv(TokenKind::String, "hello", 0), t(TokenKind::Eof, 7)]
        );
    }

    #[test]
    fn quoted_string_with_escape() {
        assert_eq!(
            lex(r#""he\"llo""#),
            vec![tv(TokenKind::String, r#"he"llo"#, 0), t(TokenKind::Eof, 9)]
        );
    }

    #[test]
    fn operators() {
        assert_eq!(
            lex("| , & ~ + - ( ) ::"),
            vec![
                t(TokenKind::Pipe, 0),
                t(TokenKind::Comma, 2),
                t(TokenKind::Ampersand, 4),
                t(TokenKind::Tilde, 6),
                t(TokenKind::Plus, 8),
                t(TokenKind::Minus, 10),
                t(TokenKind::LParen, 12),
                t(TokenKind::RParen, 14),
                t(TokenKind::ColonColon, 16),
                t(TokenKind::Eof, 18),
            ]
        );
    }

    #[test]
    fn colon_before_string() {
        assert_eq!(
            lex(r#"glob:"foo""#),
            vec![
                tv(TokenKind::Ident, "glob", 0),
                t(TokenKind::Colon, 4),
                tv(TokenKind::String, "foo", 5),
                t(TokenKind::Eof, 10),
            ]
        );
    }

    #[test]
    fn function_call() {
        assert_eq!(
            lex("all()"),
            vec![
                tv(TokenKind::Ident, "all", 0),
                t(TokenKind::LParen, 3),
                t(TokenKind::RParen, 4),
                t(TokenKind::Eof, 5),
            ]
        );
    }

    #[test]
    fn complex_expression() {
        assert_eq!(
            lex("users:: & ~billing | has(db)"),
            vec![
                tv(TokenKind::Ident, "users", 0),
                t(TokenKind::ColonColon, 5),
                t(TokenKind::Ampersand, 8),
                t(TokenKind::Tilde, 10),
                tv(TokenKind::Ident, "billing", 11),
                t(TokenKind::Pipe, 19),
                tv(TokenKind::Ident, "has", 21),
                t(TokenKind::LParen, 24),
                tv(TokenKind::Ident, "db", 25),
                t(TokenKind::RParen, 27),
                t(TokenKind::Eof, 28),
            ]
        );
    }

    #[test]
    fn whitespace_handling() {
        assert_eq!(
            lex("  users  |  billing  "),
            vec![
                tv(TokenKind::Ident, "users", 2),
                t(TokenKind::Pipe, 9),
                tv(TokenKind::Ident, "billing", 12),
                t(TokenKind::Eof, 21),
            ]
        );
    }
}
