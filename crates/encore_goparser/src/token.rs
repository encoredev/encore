use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

pub const LOWEST_PREC: i32 = 0;
pub const UNARY_PREC: i32 = 6;
pub const HIGHEST_PREC: i32 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Pos(pub i32);

pub const NO_POS: Pos = Pos(0);

impl Pos {
    pub fn is_valid(self) -> bool {
        self != NO_POS
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    pub filename: String,
    pub offset: i32,
    pub line: i32,
    pub column: i32,
}

impl Position {
    pub fn is_valid(&self) -> bool {
        self.line > 0
    }
}

impl fmt::Display for Position {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = self.filename.clone();
        if self.is_valid() {
            if !s.is_empty() {
                s.push(':');
            }
            s.push_str(&self.line.to_string());
            if self.column != 0 {
                s.push(':');
                s.push_str(&self.column.to_string());
            }
        }
        if s.is_empty() {
            s.push('-');
        }
        f.write_str(&s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(i32)]
pub enum Token {
    Illegal = 0,
    Eof,
    Comment,
    Ident,
    Int,
    Float,
    Imag,
    Char,
    String,
    Add,
    Sub,
    Mul,
    Quo,
    Rem,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    AndNot,
    AddAssign,
    SubAssign,
    MulAssign,
    QuoAssign,
    RemAssign,
    AndAssign,
    OrAssign,
    XorAssign,
    ShlAssign,
    ShrAssign,
    AndNotAssign,
    Land,
    Lor,
    Arrow,
    Inc,
    Dec,
    Eql,
    Lss,
    Gtr,
    Assign,
    Not,
    Neq,
    Leq,
    Geq,
    Define,
    Ellipsis,
    Lparen,
    Lbrack,
    Lbrace,
    Comma,
    Period,
    Rparen,
    Rbrack,
    Rbrace,
    Semicolon,
    Colon,
    Break,
    Case,
    Chan,
    Const,
    Continue,
    Default,
    Defer,
    Else,
    Fallthrough,
    For,
    Func,
    Go,
    Goto,
    If,
    Import,
    Interface,
    Map,
    Package,
    Range,
    Return,
    Select,
    Struct,
    Switch,
    Type,
    Var,
    Tilde,
}

impl Token {
    pub fn as_str(self) -> &'static str {
        match self {
            Token::Illegal => "ILLEGAL",
            Token::Eof => "EOF",
            Token::Comment => "COMMENT",
            Token::Ident => "IDENT",
            Token::Int => "INT",
            Token::Float => "FLOAT",
            Token::Imag => "IMAG",
            Token::Char => "CHAR",
            Token::String => "STRING",
            Token::Add => "+",
            Token::Sub => "-",
            Token::Mul => "*",
            Token::Quo => "/",
            Token::Rem => "%",
            Token::And => "&",
            Token::Or => "|",
            Token::Xor => "^",
            Token::Shl => "<<",
            Token::Shr => ">>",
            Token::AndNot => "&^",
            Token::AddAssign => "+=",
            Token::SubAssign => "-=",
            Token::MulAssign => "*=",
            Token::QuoAssign => "/=",
            Token::RemAssign => "%=",
            Token::AndAssign => "&=",
            Token::OrAssign => "|=",
            Token::XorAssign => "^=",
            Token::ShlAssign => "<<=",
            Token::ShrAssign => ">>=",
            Token::AndNotAssign => "&^=",
            Token::Land => "&&",
            Token::Lor => "||",
            Token::Arrow => "<-",
            Token::Inc => "++",
            Token::Dec => "--",
            Token::Eql => "==",
            Token::Lss => "<",
            Token::Gtr => ">",
            Token::Assign => "=",
            Token::Not => "!",
            Token::Neq => "!=",
            Token::Leq => "<=",
            Token::Geq => ">=",
            Token::Define => ":=",
            Token::Ellipsis => "...",
            Token::Lparen => "(",
            Token::Lbrack => "[",
            Token::Lbrace => "{",
            Token::Comma => ",",
            Token::Period => ".",
            Token::Rparen => ")",
            Token::Rbrack => "]",
            Token::Rbrace => "}",
            Token::Semicolon => ";",
            Token::Colon => ":",
            Token::Break => "break",
            Token::Case => "case",
            Token::Chan => "chan",
            Token::Const => "const",
            Token::Continue => "continue",
            Token::Default => "default",
            Token::Defer => "defer",
            Token::Else => "else",
            Token::Fallthrough => "fallthrough",
            Token::For => "for",
            Token::Func => "func",
            Token::Go => "go",
            Token::Goto => "goto",
            Token::If => "if",
            Token::Import => "import",
            Token::Interface => "interface",
            Token::Map => "map",
            Token::Package => "package",
            Token::Range => "range",
            Token::Return => "return",
            Token::Select => "select",
            Token::Struct => "struct",
            Token::Switch => "switch",
            Token::Type => "type",
            Token::Var => "var",
            Token::Tilde => "~",
        }
    }

    pub fn is_literal(self) -> bool {
        matches!(
            self,
            Token::Ident | Token::Int | Token::Float | Token::Imag | Token::Char | Token::String
        )
    }

    pub fn is_operator(self) -> bool {
        matches!(
            self,
            Token::Add
                | Token::Sub
                | Token::Mul
                | Token::Quo
                | Token::Rem
                | Token::And
                | Token::Or
                | Token::Xor
                | Token::Shl
                | Token::Shr
                | Token::AndNot
                | Token::AddAssign
                | Token::SubAssign
                | Token::MulAssign
                | Token::QuoAssign
                | Token::RemAssign
                | Token::AndAssign
                | Token::OrAssign
                | Token::XorAssign
                | Token::ShlAssign
                | Token::ShrAssign
                | Token::AndNotAssign
                | Token::Land
                | Token::Lor
                | Token::Arrow
                | Token::Inc
                | Token::Dec
                | Token::Eql
                | Token::Lss
                | Token::Gtr
                | Token::Assign
                | Token::Not
                | Token::Neq
                | Token::Leq
                | Token::Geq
                | Token::Define
                | Token::Ellipsis
                | Token::Lparen
                | Token::Lbrack
                | Token::Lbrace
                | Token::Comma
                | Token::Period
                | Token::Rparen
                | Token::Rbrack
                | Token::Rbrace
                | Token::Semicolon
                | Token::Colon
                | Token::Tilde
        )
    }

    pub fn is_keyword(self) -> bool {
        matches!(
            self,
            Token::Break
                | Token::Case
                | Token::Chan
                | Token::Const
                | Token::Continue
                | Token::Default
                | Token::Defer
                | Token::Else
                | Token::Fallthrough
                | Token::For
                | Token::Func
                | Token::Go
                | Token::Goto
                | Token::If
                | Token::Import
                | Token::Interface
                | Token::Map
                | Token::Package
                | Token::Range
                | Token::Return
                | Token::Select
                | Token::Struct
                | Token::Switch
                | Token::Type
                | Token::Var
        )
    }

    pub fn precedence(self) -> i32 {
        match self {
            Token::Lor => 1,
            Token::Land => 2,
            Token::Eql | Token::Neq | Token::Lss | Token::Leq | Token::Gtr | Token::Geq => 3,
            Token::Add | Token::Sub | Token::Or | Token::Xor => 4,
            Token::Mul
            | Token::Quo
            | Token::Rem
            | Token::Shl
            | Token::Shr
            | Token::And
            | Token::AndNot => 5,
            _ => LOWEST_PREC,
        }
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn lookup(ident: &str) -> Token {
    match ident {
        "break" => Token::Break,
        "case" => Token::Case,
        "chan" => Token::Chan,
        "const" => Token::Const,
        "continue" => Token::Continue,
        "default" => Token::Default,
        "defer" => Token::Defer,
        "else" => Token::Else,
        "fallthrough" => Token::Fallthrough,
        "for" => Token::For,
        "func" => Token::Func,
        "go" => Token::Go,
        "goto" => Token::Goto,
        "if" => Token::If,
        "import" => Token::Import,
        "interface" => Token::Interface,
        "map" => Token::Map,
        "package" => Token::Package,
        "range" => Token::Range,
        "return" => Token::Return,
        "select" => Token::Select,
        "struct" => Token::Struct,
        "switch" => Token::Switch,
        "type" => Token::Type,
        "var" => Token::Var,
        _ => Token::Ident,
    }
}

pub fn is_keyword(name: &str) -> bool {
    lookup(name).is_keyword()
}

pub fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(ch) if is_letter(ch) => {}
        _ => return false,
    }
    chars.all(|ch| is_letter(ch) || is_digit(ch))
}

pub fn is_exported(name: &str) -> bool {
    name.chars().next().is_some_and(char::is_uppercase)
}

pub(crate) fn is_letter(ch: char) -> bool {
    // ASCII first, without the table lookup: the same answer for it.
    if ch.is_ascii() {
        return ch.is_ascii_alphabetic() || ch == '_';
    }
    unicode_ident::is_xid_start(ch)
}

pub(crate) fn is_digit(ch: char) -> bool {
    // ASCII first: `_` is XID_Continue but not XID_Start, so it counts here.
    if ch.is_ascii() {
        return ch.is_ascii_digit() || ch == '_';
    }
    unicode_ident::is_xid_continue(ch) && !unicode_ident::is_xid_start(ch)
}

#[derive(Debug, Clone)]
struct LineInfo {
    offset: i32,
    filename: String,
    line: i32,
    column: i32,
}

#[derive(Debug)]
struct FileInner {
    name: String,
    base: i32,
    size: i32,
    lines: Vec<i32>,
    infos: Vec<LineInfo>,
}

#[derive(Debug, Clone)]
pub struct File {
    inner: Arc<Mutex<FileInner>>,
}

impl File {
    fn new(name: String, base: i32, size: i32) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FileInner {
                name,
                base,
                size,
                lines: vec![0],
                infos: Vec::new(),
            })),
        }
    }

    pub fn name(&self) -> String {
        self.inner.lock().expect("token file poisoned").name.clone()
    }

    pub fn base(&self) -> i32 {
        self.inner.lock().expect("token file poisoned").base
    }

    pub fn size(&self) -> i32 {
        self.inner.lock().expect("token file poisoned").size
    }

    pub fn line_count(&self) -> usize {
        self.inner.lock().expect("token file poisoned").lines.len()
    }

    /// The offset the file's last known line starts at.
    pub fn last_line_start(&self) -> i32 {
        let inner = self.inner.lock().expect("token file poisoned");
        inner.lines.last().copied().unwrap_or(0)
    }

    pub fn add_line(&self, offset: i32) {
        let mut inner = self.inner.lock().expect("token file poisoned");
        if inner.lines.last().is_none_or(|last| *last < offset) && offset < inner.size {
            inner.lines.push(offset);
        }
    }

    pub fn merge_line(&self, line: usize) {
        let mut inner = self.inner.lock().expect("token file poisoned");
        assert!(line >= 1, "invalid line number {line} (should be >= 1)");
        assert!(
            line < inner.lines.len(),
            "invalid line number {line} (should be < {})",
            inner.lines.len()
        );
        inner.lines.remove(line);
    }

    pub fn lines(&self) -> Vec<i32> {
        self.inner
            .lock()
            .expect("token file poisoned")
            .lines
            .clone()
    }

    pub fn set_lines(&self, lines: Vec<i32>) -> bool {
        let line_count = lines.len();
        let mut prev = None;
        let size = self.size();
        for offset in &lines {
            if prev.is_some_and(|p| *offset <= p) || size <= *offset {
                tracing::debug!(
                    filename = %self.name(),
                    lines = line_count,
                    size,
                    "rejected invalid token file line table"
                );
                return false;
            }
            prev = Some(*offset);
        }
        self.inner.lock().expect("token file poisoned").lines = lines;
        tracing::trace!(filename = %self.name(), lines = line_count, "set token file line table");
        true
    }

    #[tracing::instrument(level = "trace", skip_all, fields(filename = %self.name(), bytes = content.len()))]
    pub fn set_lines_for_content(&self, content: &[u8]) {
        // A line starts at 0 and after each newline that is not the last byte.
        let mut lines = Vec::new();
        if !content.is_empty() {
            lines.push(0);
            lines.extend(
                memchr::memchr_iter(b'\n', content)
                    .map(|offset| offset + 1)
                    .filter(|&start| start < content.len())
                    .map(|start| start as i32),
            );
        }
        let line_count = lines.len();
        self.inner.lock().expect("token file poisoned").lines = lines;
        tracing::trace!(lines = line_count, "set token file lines from content");
    }

    pub fn line_start(&self, line: usize) -> Pos {
        let inner = self.inner.lock().expect("token file poisoned");
        assert!(line >= 1, "invalid line number {line} (should be >= 1)");
        assert!(
            line <= inner.lines.len(),
            "invalid line number {line} (should be < {})",
            inner.lines.len()
        );
        Pos(inner.base + inner.lines[line - 1])
    }

    pub fn add_line_info(&self, offset: i32, filename: impl Into<String>, line: i32) {
        self.add_line_column_info(offset, filename, line, 1);
    }

    pub fn add_line_column_info(
        &self,
        offset: i32,
        filename: impl Into<String>,
        line: i32,
        column: i32,
    ) {
        let filename = filename.into();
        let mut inner = self.inner.lock().expect("token file poisoned");
        if inner.infos.last().is_none_or(|info| info.offset < offset) && offset < inner.size {
            tracing::trace!(
                file = %inner.name,
                adjusted_file = %filename,
                offset,
                line,
                column,
                "added token file line directive"
            );
            inner.infos.push(LineInfo {
                offset,
                filename,
                line,
                column,
            });
        }
    }

    pub fn pos(&self, offset: i32) -> Pos {
        let inner = self.inner.lock().expect("token file poisoned");
        Pos(inner.base + fix_offset(offset, inner.size))
    }

    pub fn offset(&self, pos: Pos) -> i32 {
        let inner = self.inner.lock().expect("token file poisoned");
        fix_offset(pos.0 - inner.base, inner.size)
    }

    /// The unadjusted line of `pos` (ignoring `//line` directives): what
    /// `position_for(pos, false).line` gives, without building a [`Position`].
    pub fn unadjusted_line(&self, pos: Pos) -> i32 {
        if pos == NO_POS {
            return 0;
        }
        let inner = self.inner.lock().expect("token file poisoned");
        let offset = fix_offset(pos.0 - inner.base, inner.size);
        search_i32(&inner.lines, offset).map_or(0, |idx| idx as i32 + 1)
    }

    pub fn line(&self, pos: Pos) -> i32 {
        self.position(pos).line
    }

    pub fn position(&self, pos: Pos) -> Position {
        self.position_for(pos, true)
    }

    pub fn position_for(&self, pos: Pos, adjusted: bool) -> Position {
        if pos == NO_POS {
            return Position::default();
        }
        let inner = self.inner.lock().expect("token file poisoned");
        let offset = fix_offset(pos.0 - inner.base, inner.size);
        position_for_offset(&inner, offset, adjusted)
    }

    fn contains(&self, pos: Pos) -> bool {
        let inner = self.inner.lock().expect("token file poisoned");
        inner.base <= pos.0 && pos.0 <= inner.base + inner.size
    }
}

fn fix_offset(offset: i32, size: i32) -> i32 {
    offset.clamp(0, size)
}

fn search_i32(values: &[i32], x: i32) -> Option<usize> {
    let idx = values.partition_point(|value| *value <= x);
    idx.checked_sub(1)
}

fn position_for_offset(inner: &FileInner, offset: i32, adjusted: bool) -> Position {
    let mut filename = inner.name.clone();
    let mut line = 0;
    let mut column = 0;

    if let Some(idx) = search_i32(&inner.lines, offset) {
        line = idx as i32 + 1;
        column = offset - inner.lines[idx] + 1;
    }

    if adjusted && !inner.infos.is_empty() {
        let idx = inner
            .infos
            .partition_point(|info| info.offset <= offset)
            .checked_sub(1);
        if let Some(idx) = idx {
            let alt = &inner.infos[idx];
            filename = alt.filename.clone();
            if let Some(line_idx) = search_i32(&inner.lines, alt.offset) {
                let delta = line - (line_idx as i32 + 1);
                line = alt.line + delta;
                if alt.column == 0 {
                    column = 0;
                } else if delta == 0 {
                    column = alt.column + (offset - alt.offset);
                }
            }
        }
    }

    Position {
        filename,
        offset,
        line,
        column,
    }
}

#[derive(Debug, Default)]
struct FileSetInner {
    base: i32,
    files: Vec<File>,
}

#[derive(Debug, Clone)]
pub struct FileSet {
    inner: Arc<RwLock<FileSetInner>>,
}

impl Default for FileSet {
    fn default() -> Self {
        Self::new()
    }
}

impl FileSet {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(FileSetInner {
                base: 1,
                files: Vec::new(),
            })),
        }
    }

    pub fn base(&self) -> i32 {
        self.inner.read().expect("fileset poisoned").base
    }

    pub fn add_file(&self, filename: impl Into<String>, base: i32, size: i32) -> File {
        let filename = filename.into();
        let span = tracing::debug_span!(
            "token.add_file",
            filename = %filename,
            requested_base = base,
            size
        );
        let _entered = span.enter();
        assert!(size >= 0, "invalid size {size} (should be >= 0)");
        let mut inner = self.inner.write().expect("fileset poisoned");
        let base = if base < 0 { inner.base } else { base };
        assert!(
            base >= inner.base,
            "invalid base {base} (should be >= {})",
            inner.base
        );
        let file = File::new(filename, base, size);
        inner.base = base
            .checked_add(size)
            .and_then(|value| value.checked_add(1))
            .expect("token.Pos offset overflow (> 2G of source code in file set)");
        inner.files.push(file.clone());
        inner.files.sort_by_key(File::base);
        tracing::debug!(
            base,
            next_base = inner.base,
            files = inner.files.len(),
            "added token file"
        );
        file
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub fn add_existing_files(&self, files: impl IntoIterator<Item = File>) {
        let mut inner = self.inner.write().expect("fileset poisoned");
        let mut added = 0usize;
        for file in files {
            inner.base = inner.base.max(file.base() + file.size() + 1);
            if !inner
                .files
                .iter()
                .any(|existing| Arc::ptr_eq(&existing.inner, &file.inner))
            {
                inner.files.push(file);
                added += 1;
            }
        }
        inner.files.sort_by_key(File::base);
        tracing::debug!(
            added,
            files = inner.files.len(),
            next_base = inner.base,
            "added existing token files"
        );
    }

    #[tracing::instrument(level = "debug", skip_all, fields(filename = %file.name()))]
    pub fn remove_file(&self, file: &File) {
        let mut inner = self.inner.write().expect("fileset poisoned");
        let before = inner.files.len();
        inner
            .files
            .retain(|existing| !Arc::ptr_eq(&existing.inner, &file.inner));
        tracing::debug!(
            removed = before.saturating_sub(inner.files.len()),
            files = inner.files.len(),
            "removed token file"
        );
    }

    pub fn file(&self, pos: Pos) -> Option<File> {
        if pos == NO_POS {
            return None;
        }
        self.inner
            .read()
            .expect("fileset poisoned")
            .files
            .iter()
            .find(|file| file.contains(pos))
            .cloned()
    }

    pub fn position(&self, pos: Pos) -> Position {
        self.position_for(pos, true)
    }

    pub fn position_for(&self, pos: Pos, adjusted: bool) -> Position {
        self.file(pos)
            .map(|file| file.position_for(pos, adjusted))
            .unwrap_or_default()
    }

    pub fn files(&self) -> Vec<File> {
        self.inner.read().expect("fileset poisoned").files.clone()
    }
}

pub fn new_file_set() -> FileSet {
    FileSet::new()
}
