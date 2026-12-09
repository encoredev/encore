//! Lexical tokens for svcset expressions.

use std::fmt;

/// The type of a lexical token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Illegal,
    Eof,

    // Literals
    /// Bare identifier: `[a-z_][a-z0-9_-]*`.
    Ident,
    /// Quoted string: `"..."`.
    String,

    // Delimiters
    /// `(`
    LParen,
    /// `)`
    RParen,

    // Operators
    /// `:` (pattern prefix separator)
    Colon,
    /// `::` (transitive dependency)
    ColonColon,
    /// `|` (union)
    Pipe,
    /// `,` (union / argument separator)
    Comma,
    /// `&` (intersection)
    Ampersand,
    /// `~` (complement / difference)
    Tilde,
    /// `+` (direct deps)
    Plus,
    /// `-` (direct reverse deps)
    Minus,
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            TokenKind::Illegal => "ILLEGAL",
            TokenKind::Eof => "EOF",
            TokenKind::Ident => "IDENT",
            TokenKind::String => "STRING",
            TokenKind::LParen => "(",
            TokenKind::RParen => ")",
            TokenKind::Colon => ":",
            TokenKind::ColonColon => "::",
            TokenKind::Pipe => "|",
            TokenKind::Comma => ",",
            TokenKind::Ampersand => "&",
            TokenKind::Tilde => "~",
            TokenKind::Plus => "+",
            TokenKind::Minus => "-",
        };
        f.write_str(s)
    }
}

/// A lexical token produced by the lexer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    /// Literal value for `Ident` and `String` tokens (empty otherwise).
    pub value: String,
    /// Byte offset in the input.
    pub pos: usize,
}
