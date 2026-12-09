use std::borrow::Cow;

use crate::token::{self, File, Pos, Position, Token};
use bitflags::bitflags;
use serde::{Deserialize, Serialize};

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Mode: u32 {
        const SCAN_COMMENTS = 1 << 0;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    pub position: Position,
    pub message: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorList(pub Vec<Error>);

impl ErrorList {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn push(&mut self, error: Error) {
        self.0.push(error);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedToken {
    pub position: Position,
    pub token: String,
    pub literal: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanOutput {
    pub tokens: Vec<ScannedToken>,
    pub errors: Vec<Error>,
}

/// The Go scanner, over borrowed source.
///
/// Go source is UTF-8, and nearly every caller hands over a `&str`; the
/// source is checked once, here, and when it is valid (`text`) characters are
/// read and literals sliced straight out of it. Invalid source still scans,
/// as go/scanner does it: each bad byte is an "illegal UTF-8 encoding" error
/// and a U+FFFD.
#[derive(Debug)]
pub struct Scanner<'a> {
    file: File,
    src: &'a [u8],
    /// `src`, when it is valid UTF-8.
    text: Option<&'a str>,
    /// The file's base and size, which never change: kept here so that a
    /// token's position does not lock the file.
    base: i32,
    size: i32,
    /// The start of the last line the file knows of. A newline before it is
    /// already in the file's line table (the parser fills the table before
    /// scanning), so only newlines past it are added.
    last_line: i32,
    mode: Mode,
    offset: usize,
    rd_offset: usize,
    ch: Option<char>,
    insert_semicolon: bool,
    pending_semicolon: Option<Pos>,
    pub error_count: usize,
    errors: ErrorList,
}

impl<'a> Scanner<'a> {
    #[tracing::instrument(
        level = "debug",
        skip(file, src),
        fields(filename = %file.name(), bytes = src.len(), mode = mode.bits())
    )]
    pub fn new(file: File, src: &'a [u8], mode: Mode) -> Self {
        let (base, size) = (file.base(), file.size());
        let last_line = file.last_line_start();
        let mut scanner = Self {
            file,
            src,
            text: std::str::from_utf8(src).ok(),
            base,
            size,
            last_line,
            mode,
            offset: 0,
            rd_offset: 0,
            ch: None,
            insert_semicolon: false,
            pending_semicolon: None,
            error_count: 0,
            errors: ErrorList::default(),
        };
        scanner.next();
        if scanner.ch == Some('\u{feff}') {
            scanner.next();
            tracing::trace!("skipped leading byte-order mark");
        }
        scanner
    }

    pub fn errors(&self) -> &[Error] {
        &self.errors.0
    }

    pub fn into_errors(self) -> ErrorList {
        self.errors
    }

    #[tracing::instrument(
        level = "debug",
        skip(file, src),
        fields(filename = %file.name(), bytes = src.as_ref().len(), mode = mode.bits())
    )]
    pub fn scan_all(file: File, src: impl AsRef<[u8]>, mode: Mode) -> ScanOutput {
        let src = src.as_ref();
        let mut scanner = Scanner::new(file.clone(), src, mode);
        let mut tokens = Vec::new();
        loop {
            let (pos, tok, lit) = scanner.scan();
            tokens.push(ScannedToken {
                position: file.position(pos),
                token: tok.to_string(),
                literal: lit.into_owned(),
            });
            if tok == Token::Eof {
                break;
            }
        }
        let error_count = scanner.error_count;
        tracing::debug!(tokens = tokens.len(), errors = error_count, "scan complete");
        ScanOutput {
            tokens,
            errors: scanner.into_errors().0,
        }
    }

    /// The position of a byte offset: [`File::pos`], without the lock.
    fn pos_at(&self, offset: usize) -> Pos {
        Pos(self.base + (offset as i32).clamp(0, self.size))
    }

    /// The source between two offsets, borrowed when the source is valid
    /// UTF-8 (the offsets always fall on character boundaries then).
    fn lit(&self, start: usize, end: usize) -> Cow<'a, str> {
        match self.text {
            Some(text) => Cow::Borrowed(&text[start..end]),
            None => String::from_utf8_lossy(&self.src[start..end]),
        }
    }

    fn error_at(&mut self, offset: usize, msg: impl Into<String>) {
        let message = msg.into();
        let pos = self.pos_at(offset);
        self.error_count += 1;
        tracing::debug!(offset, position = %self.file.position(pos), message = %message, "scanner error");
        self.errors.push(Error {
            position: self.file.position(pos),
            message,
        });
    }

    fn next(&mut self) {
        if self.ch == Some('\n') && self.rd_offset as i32 > self.last_line {
            self.file.add_line(self.rd_offset as i32);
            self.last_line = self.rd_offset as i32;
        }

        self.offset = self.rd_offset;
        if self.rd_offset >= self.src.len() {
            self.ch = None;
            return;
        }

        let b = self.src[self.rd_offset];
        if b == 0 {
            self.error_at(self.rd_offset, "illegal character NUL");
            self.rd_offset += 1;
            self.ch = Some('\0');
            return;
        }
        if b < 0x80 {
            self.rd_offset += 1;
            self.ch = Some(b as char);
            return;
        }

        if let Some(text) = self.text {
            // `rd_offset` is on a character boundary: every step advances by
            // a whole character.
            let ch = text[self.rd_offset..]
                .chars()
                .next()
                .expect("not at the end");
            self.rd_offset += ch.len_utf8();
            self.ch = Some(ch);
            return;
        }
        // Invalid source: decode one character from at most 4 bytes.
        let end = self.src.len().min(self.rd_offset + 4);
        match decode_char(&self.src[self.rd_offset..end]) {
            Some(ch) => {
                self.rd_offset += ch.len_utf8();
                self.ch = Some(ch);
            }
            None => {
                self.error_at(self.rd_offset, "illegal UTF-8 encoding");
                self.rd_offset += 1;
                self.ch = Some('\u{fffd}');
            }
        }
    }

    /// Steps over the current character and the run of bytes after it that
    /// `keep` accepts, leaving `ch` at the first byte it does not: what
    /// calling [`Scanner::next`] for each would do, without decoding them.
    ///
    /// The current character must not be a newline. A run always stops at a
    /// newline (lines are added one at a time), at NUL (an error), and at a
    /// non-ASCII byte unless the source is valid UTF-8, where it can only
    /// step over whole characters (no byte of a multi-byte character is
    /// ASCII) and none is an error.
    fn skip_run(&mut self, keep: impl Fn(u8) -> bool) {
        debug_assert_ne!(self.ch, Some('\n'));
        let valid = self.text.is_some();
        let run = self.src[self.rd_offset..]
            .iter()
            .take_while(|&&b| b != b'\n' && b != 0 && (b < 0x80 || valid) && keep(b))
            .count();
        self.rd_offset += run;
        self.next();
    }

    /// [`Scanner::skip_run`] up to the next `stop` byte, newline or NUL, by a
    /// vectorized search: for comment and raw-string bodies, which run long.
    /// `stop` must be ASCII.
    fn skip_until(&mut self, stop: u8) {
        if self.text.is_none() {
            return self.skip_run(|b| b != stop);
        }
        debug_assert_ne!(self.ch, Some('\n'));
        let rest = &self.src[self.rd_offset..];
        self.rd_offset += memchr::memchr3(stop, b'\n', 0, rest).unwrap_or(rest.len());
        self.next();
    }

    fn skip_whitespace(&mut self) {
        loop {
            match self.ch {
                Some(' ' | '\t' | '\r') => self.skip_run(|b| matches!(b, b' ' | b'\t' | b'\r')),
                Some('\n') if !self.insert_semicolon => self.next(),
                _ => return,
            }
        }
    }

    /// The position immediately after the last token scanned, as go/scanner's
    /// `End` gives it for a literal: past the token in the source, so a raw
    /// string's carriage returns count though its literal drops them.
    pub fn end(&self) -> Pos {
        self.pos_at(self.offset)
    }

    /// The next token: its position, kind, and literal text (empty for
    /// operators and delimiters, `"\n"` for an implicit semicolon).
    pub fn scan(&mut self) -> (Pos, Token, Cow<'a, str>) {
        if let Some(pos) = self.pending_semicolon.take() {
            self.insert_semicolon = false;
            return (pos, Token::Semicolon, Cow::Borrowed("\n"));
        }

        self.skip_whitespace();

        let pos = self.pos_at(self.offset);
        let mut insert_semicolon = false;

        let (tok, lit) = match self.ch {
            None => {
                if self.insert_semicolon {
                    self.insert_semicolon = false;
                    return (pos, Token::Semicolon, Cow::Borrowed("\n"));
                }
                (Token::Eof, Cow::Borrowed(""))
            }
            Some('\n') => {
                self.next();
                self.insert_semicolon = false;
                return (pos, Token::Semicolon, Cow::Borrowed("\n"));
            }
            Some(ch) if token::is_letter(ch) => {
                let lit = self.scan_identifier();
                let tok = token::lookup(&lit);
                insert_semicolon = matches!(
                    tok,
                    Token::Ident
                        | Token::Break
                        | Token::Continue
                        | Token::Fallthrough
                        | Token::Return
                );
                (tok, lit)
            }
            Some(ch) if ch.is_ascii_digit() => {
                let (tok, lit) = self.scan_number(false);
                insert_semicolon = true;
                (tok, lit)
            }
            Some('"') => {
                insert_semicolon = true;
                (Token::String, self.scan_string())
            }
            Some('\'') => {
                insert_semicolon = true;
                (Token::Char, self.scan_rune())
            }
            Some('`') => {
                insert_semicolon = true;
                (Token::String, self.scan_raw_string())
            }
            Some(':') => {
                self.next();
                if self.ch == Some('=') {
                    self.next();
                    (Token::Define, Cow::Borrowed(""))
                } else {
                    (Token::Colon, Cow::Borrowed(""))
                }
            }
            Some('.') => {
                self.next();
                if self.ch == Some('.') {
                    self.next();
                    if self.ch == Some('.') {
                        self.next();
                        (Token::Ellipsis, Cow::Borrowed(""))
                    } else {
                        self.error_at(self.offset, "expected '.'");
                        (Token::Illegal, Cow::Borrowed("."))
                    }
                } else if self.ch.is_some_and(|ch| ch.is_ascii_digit()) {
                    let (tok, lit) = self.scan_number(true);
                    insert_semicolon = true;
                    (tok, lit)
                } else {
                    (Token::Period, Cow::Borrowed(""))
                }
            }
            Some(',') => {
                self.next();
                (Token::Comma, Cow::Borrowed(""))
            }
            Some(';') => {
                self.next();
                (Token::Semicolon, Cow::Borrowed(";"))
            }
            Some('(') => {
                self.next();
                (Token::Lparen, Cow::Borrowed(""))
            }
            Some(')') => {
                self.next();
                insert_semicolon = true;
                (Token::Rparen, Cow::Borrowed(""))
            }
            Some('[') => {
                self.next();
                (Token::Lbrack, Cow::Borrowed(""))
            }
            Some(']') => {
                self.next();
                insert_semicolon = true;
                (Token::Rbrack, Cow::Borrowed(""))
            }
            Some('{') => {
                self.next();
                (Token::Lbrace, Cow::Borrowed(""))
            }
            Some('}') => {
                self.next();
                insert_semicolon = true;
                (Token::Rbrace, Cow::Borrowed(""))
            }
            Some('+') => {
                self.next();
                match self.ch {
                    Some('+') => {
                        self.next();
                        insert_semicolon = true;
                        (Token::Inc, Cow::Borrowed(""))
                    }
                    Some('=') => {
                        self.next();
                        (Token::AddAssign, Cow::Borrowed(""))
                    }
                    _ => (Token::Add, Cow::Borrowed("")),
                }
            }
            Some('-') => {
                self.next();
                match self.ch {
                    Some('-') => {
                        self.next();
                        insert_semicolon = true;
                        (Token::Dec, Cow::Borrowed(""))
                    }
                    Some('=') => {
                        self.next();
                        (Token::SubAssign, Cow::Borrowed(""))
                    }
                    _ => (Token::Sub, Cow::Borrowed("")),
                }
            }
            Some('*') => {
                self.next();
                if self.ch == Some('=') {
                    self.next();
                    (Token::MulAssign, Cow::Borrowed(""))
                } else {
                    (Token::Mul, Cow::Borrowed(""))
                }
            }
            Some('/') => return self.scan_slash(pos),
            Some('%') => {
                self.next();
                if self.ch == Some('=') {
                    self.next();
                    (Token::RemAssign, Cow::Borrowed(""))
                } else {
                    (Token::Rem, Cow::Borrowed(""))
                }
            }
            Some('&') => {
                self.next();
                match self.ch {
                    Some('&') => {
                        self.next();
                        (Token::Land, Cow::Borrowed(""))
                    }
                    Some('=') => {
                        self.next();
                        (Token::AndAssign, Cow::Borrowed(""))
                    }
                    Some('^') => {
                        self.next();
                        if self.ch == Some('=') {
                            self.next();
                            (Token::AndNotAssign, Cow::Borrowed(""))
                        } else {
                            (Token::AndNot, Cow::Borrowed(""))
                        }
                    }
                    _ => (Token::And, Cow::Borrowed("")),
                }
            }
            Some('|') => {
                self.next();
                match self.ch {
                    Some('|') => {
                        self.next();
                        (Token::Lor, Cow::Borrowed(""))
                    }
                    Some('=') => {
                        self.next();
                        (Token::OrAssign, Cow::Borrowed(""))
                    }
                    _ => (Token::Or, Cow::Borrowed("")),
                }
            }
            Some('^') => {
                self.next();
                if self.ch == Some('=') {
                    self.next();
                    (Token::XorAssign, Cow::Borrowed(""))
                } else {
                    (Token::Xor, Cow::Borrowed(""))
                }
            }
            Some('<') => {
                self.next();
                match self.ch {
                    Some('<') => {
                        self.next();
                        if self.ch == Some('=') {
                            self.next();
                            (Token::ShlAssign, Cow::Borrowed(""))
                        } else {
                            (Token::Shl, Cow::Borrowed(""))
                        }
                    }
                    Some('-') => {
                        self.next();
                        (Token::Arrow, Cow::Borrowed(""))
                    }
                    Some('=') => {
                        self.next();
                        (Token::Leq, Cow::Borrowed(""))
                    }
                    _ => (Token::Lss, Cow::Borrowed("")),
                }
            }
            Some('>') => {
                self.next();
                match self.ch {
                    Some('>') => {
                        self.next();
                        if self.ch == Some('=') {
                            self.next();
                            (Token::ShrAssign, Cow::Borrowed(""))
                        } else {
                            (Token::Shr, Cow::Borrowed(""))
                        }
                    }
                    Some('=') => {
                        self.next();
                        (Token::Geq, Cow::Borrowed(""))
                    }
                    _ => (Token::Gtr, Cow::Borrowed("")),
                }
            }
            Some('=') => {
                self.next();
                if self.ch == Some('=') {
                    self.next();
                    (Token::Eql, Cow::Borrowed(""))
                } else {
                    (Token::Assign, Cow::Borrowed(""))
                }
            }
            Some('!') => {
                self.next();
                if self.ch == Some('=') {
                    self.next();
                    (Token::Neq, Cow::Borrowed(""))
                } else {
                    (Token::Not, Cow::Borrowed(""))
                }
            }
            Some('~') => {
                self.next();
                (Token::Tilde, Cow::Borrowed(""))
            }
            Some(ch) => {
                let lit = Cow::Owned(ch.to_string());
                self.error_at(self.offset, format!("illegal character {}", quote_char(ch)));
                self.next();
                (Token::Illegal, lit)
            }
        };

        if tok != Token::Comment
            || (self.mode.contains(Mode::SCAN_COMMENTS) && self.pending_semicolon.is_none())
        {
            self.insert_semicolon = insert_semicolon;
        }

        (pos, tok, lit)
    }

    fn scan_slash(&mut self, pos: Pos) -> (Pos, Token, Cow<'a, str>) {
        self.next();
        match self.ch {
            Some('/') => {
                let (lit, has_newline) = self.scan_comment(false);
                self.apply_line_directive(&lit);
                if self.insert_semicolon && has_newline && !self.mode.contains(Mode::SCAN_COMMENTS)
                {
                    self.insert_semicolon = false;
                    return (pos, Token::Semicolon, Cow::Borrowed("\n"));
                }
                if self.mode.contains(Mode::SCAN_COMMENTS) {
                    if self.insert_semicolon && has_newline {
                        self.pending_semicolon = Some(pos);
                    }
                    (pos, Token::Comment, lit)
                } else {
                    self.scan()
                }
            }
            Some('*') => {
                let (lit, has_newline) = self.scan_comment(true);
                self.apply_line_directive(&lit);
                if self.insert_semicolon && has_newline && !self.mode.contains(Mode::SCAN_COMMENTS)
                {
                    self.insert_semicolon = false;
                    return (pos, Token::Semicolon, Cow::Borrowed("\n"));
                }
                if self.mode.contains(Mode::SCAN_COMMENTS) {
                    if self.insert_semicolon && has_newline {
                        self.pending_semicolon = Some(pos);
                    }
                    (pos, Token::Comment, lit)
                } else {
                    self.scan()
                }
            }
            Some('=') => {
                self.next();
                self.insert_semicolon = false;
                (pos, Token::QuoAssign, Cow::Borrowed(""))
            }
            _ => {
                self.insert_semicolon = false;
                (pos, Token::Quo, Cow::Borrowed(""))
            }
        }
    }

    fn scan_identifier(&mut self) -> Cow<'a, str> {
        let start = self.offset;
        while let Some(ch) = self.ch {
            if token::is_letter(ch) || token::is_digit(ch) {
                self.skip_run(|b| b.is_ascii_alphanumeric() || b == b'_');
            } else {
                break;
            }
        }
        self.lit(start, self.offset)
    }

    /// Scan a numeric literal, ported from go/scanner's `scanNumber`. When
    /// `seen_decimal_point` is set the leading `.` was already consumed by the
    /// caller, so the literal begins one byte before the current offset and is a
    /// decimal float.
    fn scan_number(&mut self, seen_decimal_point: bool) -> (Token, Cow<'a, str>) {
        let start = if seen_decimal_point {
            self.offset.saturating_sub(1)
        } else {
            self.offset
        };
        let mut tok;
        // Go's digit scanner consumes any decimal digit for base <= 10 (only
        // recording out-of-range digits as errors), so the only distinction that
        // affects which characters are consumed is decimal vs. hexadecimal.
        let mut digit_base = 10u32;

        if seen_decimal_point {
            // Leading '.' fraction; always a decimal float.
            tok = Token::Float;
            self.scan_digits(digit_base);
        } else {
            // Integer part, possibly with a base prefix.
            tok = Token::Int;
            if self.ch == Some('0') {
                self.next();
                match self.ch.map(|ch| ch.to_ascii_lowercase()) {
                    Some('x') => {
                        self.next();
                        digit_base = 16;
                    }
                    Some('o') | Some('b') => {
                        self.next();
                    }
                    _ => {}
                }
            }
            self.scan_digits(digit_base);

            // Fractional part.
            if self.ch == Some('.') {
                tok = Token::Float;
                self.next();
                self.scan_digits(digit_base);
            }
        }

        // Exponent ('e'/'E' for decimal, 'p'/'P' for hexadecimal).
        if matches!(self.ch.map(|ch| ch.to_ascii_lowercase()), Some('e' | 'p')) {
            tok = Token::Float;
            self.next();
            self.scan_exponent();
        }

        // Imaginary suffix.
        if self.ch == Some('i') {
            tok = Token::Imag;
            self.next();
        }

        let lit = self.lit(start, self.offset);
        (tok, lit)
    }

    fn scan_digits(&mut self, base: u32) {
        while let Some(ch) = self.ch {
            if ch == '_' || ch.is_digit(base) {
                self.next();
            } else {
                break;
            }
        }
    }

    fn scan_exponent(&mut self) {
        if matches!(self.ch, Some('+' | '-')) {
            self.next();
        }
        self.scan_digits(10);
    }

    fn scan_string(&mut self) -> Cow<'a, str> {
        let start = self.offset;
        self.next();
        while let Some(ch) = self.ch {
            if ch == '"' {
                self.next();
                return self.lit(start, self.offset);
            }
            if ch == '\n' {
                self.error_at(start, "string literal not terminated");
                return self.lit(start, self.offset);
            }
            if ch == '\\' {
                self.next();
                self.scan_escape('"');
            } else {
                self.skip_run(|b| b != b'"' && b != b'\\');
            }
        }
        self.error_at(start, "string literal not terminated");
        self.lit(start, self.offset)
    }

    fn scan_rune(&mut self) -> Cow<'a, str> {
        let start = self.offset;
        self.next();
        while let Some(ch) = self.ch {
            if ch == '\'' {
                self.next();
                return self.lit(start, self.offset);
            }
            if ch == '\n' {
                self.error_at(start, "rune literal not terminated");
                return self.lit(start, self.offset);
            }
            if ch == '\\' {
                self.next();
                self.scan_escape('\'');
            } else {
                self.next();
            }
        }
        self.error_at(start, "rune literal not terminated");
        self.lit(start, self.offset)
    }

    fn scan_raw_string(&mut self) -> Cow<'a, str> {
        let start = self.offset;
        self.next();
        while let Some(ch) = self.ch {
            if ch == '`' {
                self.next();
                return self.lit(start, self.offset);
            }
            if ch == '\n' {
                self.next();
            } else {
                self.skip_until(b'`');
            }
        }
        self.error_at(start, "raw string literal not terminated");
        self.lit(start, self.offset)
    }

    fn scan_escape(&mut self, quote: char) {
        match self.ch {
            Some(ch)
                if ch == quote || matches!(ch, 'a' | 'b' | 'f' | 'n' | 'r' | 't' | 'v' | '\\') =>
            {
                self.next();
            }
            Some('0'..='7') => {
                for _ in 0..3 {
                    if matches!(self.ch, Some('0'..='7')) {
                        self.next();
                    }
                }
            }
            Some('x') => {
                self.next();
                for _ in 0..2 {
                    if self.ch.is_some_and(|ch| ch.is_ascii_hexdigit()) {
                        self.next();
                    }
                }
            }
            Some('u') => {
                self.next();
                for _ in 0..4 {
                    if self.ch.is_some_and(|ch| ch.is_ascii_hexdigit()) {
                        self.next();
                    }
                }
            }
            Some('U') => {
                self.next();
                for _ in 0..8 {
                    if self.ch.is_some_and(|ch| ch.is_ascii_hexdigit()) {
                        self.next();
                    }
                }
            }
            Some(ch) => {
                self.error_at(
                    self.offset,
                    format!("unknown escape sequence {}", quote_char(ch)),
                );
                self.next();
            }
            None => {}
        }
    }

    fn scan_comment(&mut self, block: bool) -> (Cow<'a, str>, bool) {
        let start = self.offset.saturating_sub(1);
        let mut has_newline = false;
        if block {
            self.next();
            while let Some(ch) = self.ch {
                if ch == '\n' {
                    has_newline = true;
                    self.next();
                    continue;
                }
                if ch == '*' {
                    self.next();
                    if self.ch == Some('/') {
                        self.next();
                        return (self.lit(start, self.offset), has_newline);
                    }
                    continue;
                }
                self.skip_until(b'*');
            }
            self.error_at(start, "comment not terminated");
        } else {
            self.next();
            while let Some(ch) = self.ch {
                if ch == '\n' {
                    has_newline = true;
                    break;
                }
                // Nothing but the newline ends it.
                self.skip_until(b'\n');
            }
        }
        (self.lit(start, self.offset), has_newline)
    }

    fn apply_line_directive(&mut self, lit: &str) {
        let Some(rest) = line_directive_body(lit) else {
            return;
        };
        let Some((filename, line, column)) = parse_line_directive(rest) else {
            return;
        };
        let offset = if lit.starts_with("//line ") && self.ch == Some('\n') {
            self.offset + 1
        } else {
            self.offset
        };
        self.file
            .add_line_column_info(offset as i32, filename, line, column);
    }
}

/// The character `bytes` starts with, or `None` when they don't start with a
/// valid UTF-8 encoding.
fn decode_char(bytes: &[u8]) -> Option<char> {
    let valid = match std::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) => std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()?,
    };
    valid.chars().next()
}

fn quote_char(ch: char) -> String {
    match ch {
        '\0' => "NUL".to_string(),
        ch if ch.is_control() => format!("U+{:04X}", ch as u32),
        ch => format!("{ch:?}"),
    }
}

fn line_directive_body(lit: &str) -> Option<&str> {
    if let Some(rest) = lit.strip_prefix("//line ") {
        Some(rest.trim_end())
    } else if lit.starts_with("/*line ") && lit.ends_with("*/") {
        Some(lit[7..lit.len() - 2].trim())
    } else {
        None
    }
}

fn parse_line_directive(body: &str) -> Option<(String, i32, i32)> {
    let (head, last) = body.rsplit_once(':')?;
    let last_num = last.parse::<i32>().ok()?;
    if let Some((filename, line_part)) = head.rsplit_once(':')
        && let Ok(line) = line_part.parse::<i32>()
    {
        return Some((filename.to_string(), line, last_num));
    }
    Some((head.to_string(), last_num, 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::token::FileSet;

    fn scan(src: &[u8]) -> ScanOutput {
        let fset = FileSet::new();
        let file = fset.add_file("x.go", -1, src.len() as i32);
        Scanner::scan_all(file, src, Mode::empty())
    }

    #[test]
    fn scans_non_ascii_text() {
        let out = scan("π := \"héllo\" // ünïcode\n".as_bytes());
        assert!(out.errors.is_empty(), "{:?}", out.errors);
        let literals: Vec<&str> = out.tokens.iter().map(|t| t.literal.as_str()).collect();
        assert_eq!(literals[0], "π");
        assert!(literals.contains(&"\"héllo\""), "{literals:?}");
    }

    #[test]
    fn reports_invalid_utf8() {
        // A stray continuation byte, and a two-byte sequence cut off by the
        // end of the file.
        let out = scan(b"x \x80 y \xc3");
        let illegal = out
            .errors
            .iter()
            .filter(|e| e.message == "illegal UTF-8 encoding")
            .count();
        assert_eq!(illegal, 2, "{:?}", out.errors);
    }
}
