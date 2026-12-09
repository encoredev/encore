//! Parsing and evaluation of Go build constraint lines, ported faithfully from
//! the official `go/build/constraint` package.
//!
//! Both the modern `//go:build` syntax and the legacy `// +build` syntax are
//! supported via [`parse`]. The resulting [`Expr`] can be evaluated against a
//! set of satisfied tags ([`Expr::eval`]), rendered back to `//go:build` syntax
//! ([`std::fmt::Display`]), reduced to the minimum implied Go version
//! ([`go_version`]), or converted into `// +build` lines ([`plus_build_lines`]).

use std::fmt;

/// Maximum number of operators allowed in a `//go:build` expression, guarding
/// against stack exhaustion during parsing (matches go/build/constraint).
const MAX_SIZE: usize = 1000;

/// Maximum number of AND/OR operators allowed in legacy `// +build` syntax.
const MAX_OLD_SIZE: usize = 100;

/// A build-tag constraint expression. The variants mirror go/build/constraint's
/// `*TagExpr`, `*NotExpr`, `*AndExpr`, and `*OrExpr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    /// A single build tag, e.g. `linux` or `go1.21`.
    Tag(String),
    /// The negation `!X`.
    Not(Box<Expr>),
    /// The conjunction `X && Y`.
    And(Box<Expr>, Box<Expr>),
    /// The disjunction `X || Y`.
    Or(Box<Expr>, Box<Expr>),
}

/// A syntax error in a parsed build expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    /// Byte offset in the input where the error was detected.
    pub offset: usize,
    /// Description of the error.
    pub message: String,
}

impl fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SyntaxError {}

/// The error returned by [`parse`] and [`plus_build_lines`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The line is not a build constraint at all.
    NotConstraint,
    /// A `//go:build` expression failed to parse.
    Syntax(SyntaxError),
    /// The expression is too complex for `// +build` lines.
    TooComplex,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotConstraint => f.write_str("not a build constraint"),
            Error::Syntax(e) => write!(f, "{e}"),
            Error::TooComplex => f.write_str("expression too complex for // +build lines"),
        }
    }
}

impl std::error::Error for Error {}

impl Expr {
    fn tag(t: impl Into<String>) -> Expr {
        Expr::Tag(t.into())
    }
    fn not(x: Expr) -> Expr {
        Expr::Not(Box::new(x))
    }
    fn and(x: Expr, y: Expr) -> Expr {
        Expr::And(Box::new(x), Box::new(y))
    }
    fn or(x: Expr, y: Expr) -> Expr {
        Expr::Or(Box::new(x), Box::new(y))
    }

    /// Reports whether the expression evaluates to true, calling `ok(tag)` to
    /// determine whether each build tag is satisfied. Like go/build/constraint,
    /// both operands of `&&`/`||` are always evaluated so `ok` observes every
    /// tag in the expression.
    pub fn eval(&self, mut ok: impl FnMut(&str) -> bool) -> bool {
        self.eval_inner(&mut ok)
    }

    fn eval_inner(&self, ok: &mut dyn FnMut(&str) -> bool) -> bool {
        match self {
            Expr::Tag(t) => ok(t),
            Expr::Not(x) => !x.eval_inner(ok),
            Expr::And(x, y) => {
                let xok = x.eval_inner(ok);
                let yok = y.eval_inner(ok);
                xok && yok
            }
            Expr::Or(x, y) => {
                let xok = x.eval_inner(ok);
                let yok = y.eval_inner(ok);
                xok || yok
            }
        }
    }
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Expr::Tag(t) => f.write_str(t),
            Expr::Not(x) => match x.as_ref() {
                Expr::And(..) | Expr::Or(..) => write!(f, "!({x})"),
                _ => write!(f, "!{x}"),
            },
            Expr::And(x, y) => write!(f, "{} && {}", and_arg(x), and_arg(y)),
            Expr::Or(x, y) => write!(f, "{} || {}", or_arg(x), or_arg(y)),
        }
    }
}

/// Render `x` as an operand of `&&`, parenthesizing a top-level `||`.
fn and_arg(x: &Expr) -> String {
    match x {
        Expr::Or(..) => format!("({x})"),
        _ => x.to_string(),
    }
}

/// Render `x` as an operand of `||`, parenthesizing a top-level `&&`.
fn or_arg(x: &Expr) -> String {
    match x {
        Expr::And(..) => format!("({x})"),
        _ => x.to_string(),
    }
}

/// Parse a single build constraint line of the form `//go:build ...` or
/// `// +build ...` into the corresponding boolean expression.
pub fn parse(line: &str) -> Result<Expr, Error> {
    if let Some(text) = split_go_build(line) {
        return parse_expr(&text).map_err(Error::Syntax);
    }
    if let Some(text) = split_plus_build(line) {
        return parse_plus_build_expr(&text);
    }
    Err(Error::NotConstraint)
}

/// Reports whether the line is a `//go:build` constraint (prefix check only).
pub fn is_go_build(line: &str) -> bool {
    split_go_build(line).is_some()
}

/// Reports whether the line is a `// +build` constraint (prefix check only).
pub fn is_plus_build(line: &str) -> bool {
    split_plus_build(line).is_some()
}

/// Split the leading `//go:build` prefix from the expression text. Returns
/// `None` if the line is not a `//go:build` line or contains multiple lines.
fn split_go_build(line: &str) -> Option<String> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    if line.contains('\n') {
        return None;
    }
    if !line.starts_with("//go:build") {
        return None;
    }
    let line = line.trim();
    let line = &line["//go:build".len()..];
    let trim = line.trim();
    // If trimming after removing the prefix shrinks the text, the prefix was
    // followed by whitespace (a real //go:build line); "//go:build" alone (line
    // == "") also counts.
    if line.len() == trim.len() && !line.is_empty() {
        return None;
    }
    Some(trim.to_string())
}

/// Split the leading `// +build` prefix from the expression text. Returns `None`
/// if the line is not a `// +build` line or contains multiple lines.
fn split_plus_build(line: &str) -> Option<String> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    if line.contains('\n') {
        return None;
    }
    let line = line.strip_prefix("//")?;
    // The space is optional; "//+build" is recognized too.
    let line = line.trim();
    let line = line.strip_prefix("+build")?;
    let trim = line.trim();
    if line.len() == trim.len() && !line.is_empty() {
        return None;
    }
    Some(trim.to_string())
}

// ----------------------------------------------------------------------------
// //go:build expression parser.

struct ExprParser<'a> {
    s: &'a [u8],
    i: usize,
    tok: String,
    is_tag: bool,
    pos: usize,
    size: usize,
}

fn parse_expr(text: &str) -> Result<Expr, SyntaxError> {
    let mut p = ExprParser {
        s: text.as_bytes(),
        i: 0,
        tok: String::new(),
        is_tag: false,
        pos: 0,
        size: 0,
    };
    let x = p.or()?;
    if !p.tok.is_empty() {
        return Err(SyntaxError {
            offset: p.pos,
            message: format!("unexpected token {}", p.tok),
        });
    }
    Ok(x)
}

impl<'a> ExprParser<'a> {
    fn or(&mut self) -> Result<Expr, SyntaxError> {
        let mut x = self.and()?;
        while self.tok == "||" {
            let y = self.and()?;
            x = Expr::or(x, y);
        }
        Ok(x)
    }

    fn and(&mut self) -> Result<Expr, SyntaxError> {
        let mut x = self.not()?;
        while self.tok == "&&" {
            let y = self.not()?;
            x = Expr::and(x, y);
        }
        Ok(x)
    }

    fn not(&mut self) -> Result<Expr, SyntaxError> {
        self.size += 1;
        if self.size > MAX_SIZE {
            return Err(SyntaxError {
                offset: self.pos,
                message: "build expression too large".to_string(),
            });
        }
        self.lex()?;
        if self.tok == "!" {
            self.lex()?;
            if self.tok == "!" {
                return Err(SyntaxError {
                    offset: self.pos,
                    message: "double negation not allowed".to_string(),
                });
            }
            return Ok(Expr::not(self.atom()?));
        }
        self.atom()
    }

    fn atom(&mut self) -> Result<Expr, SyntaxError> {
        if self.tok == "(" {
            let pos = self.pos;
            let x = self.or().map_err(|mut e| {
                if e.message == "unexpected end of expression" {
                    e.message = "missing close paren".to_string();
                }
                e
            })?;
            if self.tok != ")" {
                return Err(SyntaxError {
                    offset: pos,
                    message: "missing close paren".to_string(),
                });
            }
            self.lex()?;
            return Ok(x);
        }

        if !self.is_tag {
            if self.tok.is_empty() {
                return Err(SyntaxError {
                    offset: self.pos,
                    message: "unexpected end of expression".to_string(),
                });
            }
            return Err(SyntaxError {
                offset: self.pos,
                message: format!("unexpected token {}", self.tok),
            });
        }
        let tok = std::mem::take(&mut self.tok);
        self.lex()?;
        Ok(Expr::tag(tok))
    }

    fn lex(&mut self) -> Result<(), SyntaxError> {
        self.is_tag = false;
        while self.i < self.s.len() && (self.s[self.i] == b' ' || self.s[self.i] == b'\t') {
            self.i += 1;
        }
        if self.i >= self.s.len() {
            self.tok = String::new();
            self.pos = self.i;
            return Ok(());
        }
        match self.s[self.i] {
            b'(' | b')' | b'!' => {
                self.pos = self.i;
                self.tok = (self.s[self.i] as char).to_string();
                self.i += 1;
                return Ok(());
            }
            b'&' | b'|' => {
                if self.i + 1 >= self.s.len() || self.s[self.i + 1] != self.s[self.i] {
                    return Err(SyntaxError {
                        offset: self.i,
                        message: format!("invalid syntax at {}", self.s[self.i] as char),
                    });
                }
                self.pos = self.i;
                self.tok = String::from_utf8_lossy(&self.s[self.i..self.i + 2]).into_owned();
                self.i += 2;
                return Ok(());
            }
            _ => {}
        }

        let rest = match std::str::from_utf8(&self.s[self.i..]) {
            Ok(s) => s,
            Err(_) => {
                return Err(SyntaxError {
                    offset: self.i,
                    message: "invalid syntax".to_string(),
                });
            }
        };
        let mut end = rest.len();
        for (idx, c) in rest.char_indices() {
            if !is_tag_char(c) {
                end = idx;
                break;
            }
        }
        if end == 0 {
            let c = rest.chars().next().unwrap_or('\u{fffd}');
            return Err(SyntaxError {
                offset: self.i,
                message: format!("invalid syntax at {c}"),
            });
        }
        self.pos = self.i;
        self.tok = rest[..end].to_string();
        self.i += end;
        self.is_tag = true;
        Ok(())
    }
}

fn is_tag_char(c: char) -> bool {
    c.is_alphabetic() || c.is_numeric() || c == '_' || c == '.'
}

// ----------------------------------------------------------------------------
// Legacy // +build expression parser.

fn parse_plus_build_expr(text: &str) -> Result<Expr, Error> {
    let mut size = 0usize;
    let mut x: Option<Expr> = None;
    for clause in text.split_whitespace() {
        let mut y: Option<Expr> = None;
        for lit in clause.split(',') {
            let z = if lit.starts_with("!!") || lit == "!" {
                Expr::tag("ignore")
            } else {
                let (neg, lit) = if let Some(rest) = lit.strip_prefix('!') {
                    (true, rest)
                } else {
                    (false, lit)
                };
                let mut zz = if is_valid_tag(lit) {
                    Expr::tag(lit)
                } else {
                    Expr::tag("ignore")
                };
                if neg {
                    zz = Expr::not(zz);
                }
                zz
            };
            y = Some(match y {
                None => z,
                Some(y) => {
                    size += 1;
                    if size > MAX_OLD_SIZE {
                        return Err(Error::TooComplex);
                    }
                    Expr::and(y, z)
                }
            });
        }
        let y = y.expect("clause has at least one literal");
        x = Some(match x {
            None => y,
            Some(x) => {
                size += 1;
                if size > MAX_OLD_SIZE {
                    return Err(Error::TooComplex);
                }
                Expr::or(x, y)
            }
        });
    }
    Ok(x.unwrap_or_else(|| Expr::tag("ignore")))
}

/// Reports whether the word is a valid build tag (letters, digits, underscores,
/// or dots; unlike Go identifiers, all-digit words such as `386` are allowed).
fn is_valid_tag(word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    word.chars().all(is_tag_char)
}

// ----------------------------------------------------------------------------
// Minimum Go version.

/// Returns the minimum Go version implied by a build expression, or an empty
/// string if the expression can be satisfied without any Go version tag. For
/// example `go_version` of `linux && go1.22` is `"go1.22"`.
pub fn go_version(x: &Expr) -> String {
    let v = min_version(x, 1);
    if v < 0 {
        String::new()
    } else if v == 0 {
        "go1".to_string()
    } else {
        format!("go1.{v}")
    }
}

/// Minimum Go major version (9 for go1.9) implied by `z`, or by `!z` when
/// `sign < 0`; `-1` means no Go version is implied.
fn min_version(z: &Expr, sign: i32) -> i64 {
    match z {
        Expr::And(x, y) => {
            let (a, b) = (min_version(x, sign), min_version(y, sign));
            if sign < 0 { a.min(b) } else { a.max(b) }
        }
        Expr::Or(x, y) => {
            let (a, b) = (min_version(x, sign), min_version(y, sign));
            if sign < 0 { a.max(b) } else { a.min(b) }
        }
        Expr::Not(x) => min_version(x, -sign),
        Expr::Tag(t) => {
            if sign < 0 {
                return -1;
            }
            if t == "go1" {
                return 0;
            }
            match t.split_once("go1.") {
                Some((_, after)) => after.parse::<i64>().unwrap_or(-1),
                None => -1,
            }
        }
    }
}

// ----------------------------------------------------------------------------
// Conversion back to // +build lines.

/// Returns a sequence of `// +build` lines that evaluate to the expression `x`,
/// or [`Error::TooComplex`] if the expression cannot be represented that way.
pub fn plus_build_lines(x: &Expr) -> Result<Vec<String>, Error> {
    // Push all NOTs down to the leaves so //go:build !(x && y) becomes !x || !y.
    let x = push_not(x, false);

    // Split into AND of ORs of ANDs of literals (tag or NOT tag).
    let mut split: Vec<Vec<Vec<Expr>>> = Vec::new();
    for or in append_split_and(Vec::new(), &x) {
        let mut ands: Vec<Vec<Expr>> = Vec::new();
        for and in append_split_or(Vec::new(), &or) {
            let mut lits: Vec<Expr> = Vec::new();
            for lit in append_split_and(Vec::new(), &and) {
                match lit {
                    Expr::Tag(_) | Expr::Not(_) => lits.push(lit),
                    _ => return Err(Error::TooComplex),
                }
            }
            ands.push(lits);
        }
        split.push(ands);
    }

    // If no actual OR'ing happens, push the top-level ANDs to the bottom so we
    // emit a single // +build line instead of many.
    let max_or = split.iter().map(Vec::len).max().unwrap_or(0);
    if max_or == 1 {
        let mut lits: Vec<Expr> = Vec::new();
        for or in split {
            lits.extend(or.into_iter().next().unwrap_or_default());
        }
        split = vec![vec![lits]];
    }

    let mut lines = Vec::new();
    for or in split {
        let mut line = String::from("// +build");
        for and in or {
            let clause = and
                .iter()
                .map(Expr::to_string)
                .collect::<Vec<_>>()
                .join(",");
            line.push(' ');
            line.push_str(&clause);
        }
        lines.push(line);
    }
    Ok(lines)
}

/// Apply De Morgan's laws to push negations down to tags.
fn push_not(x: &Expr, not: bool) -> Expr {
    match x {
        Expr::Not(inner) => {
            if matches!(inner.as_ref(), Expr::Tag(_)) && !not {
                x.clone()
            } else {
                push_not(inner, !not)
            }
        }
        Expr::Tag(_) => {
            if not {
                Expr::not(x.clone())
            } else {
                x.clone()
            }
        }
        Expr::And(a, b) => {
            let x1 = push_not(a, not);
            let y1 = push_not(b, not);
            if not {
                Expr::or(x1, y1)
            } else {
                Expr::and(x1, y1)
            }
        }
        Expr::Or(a, b) => {
            let x1 = push_not(a, not);
            let y1 = push_not(b, not);
            if not {
                Expr::and(x1, y1)
            } else {
                Expr::or(x1, y1)
            }
        }
    }
}

fn append_split_and(mut list: Vec<Expr>, x: &Expr) -> Vec<Expr> {
    if let Expr::And(a, b) = x {
        list = append_split_and(list, a);
        list = append_split_and(list, b);
        list
    } else {
        list.push(x.clone());
        list
    }
}

fn append_split_or(mut list: Vec<Expr>, x: &Expr) -> Vec<Expr> {
    if let Expr::Or(a, b) = x {
        list = append_split_or(list, a);
        list = append_split_or(list, b);
        list
    } else {
        list.push(x.clone());
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(line: &str) -> Expr {
        parse(line).expect("parse")
    }

    #[test]
    fn parses_and_renders_go_build() {
        assert_eq!(
            parse_str("//go:build linux && go1.22").to_string(),
            "linux && go1.22"
        );
        assert_eq!(
            parse_str("//go:build (linux || darwin) && !cgo").to_string(),
            "(linux || darwin) && !cgo"
        );
        assert_eq!(parse_str("//go:build !(a && b)").to_string(), "!(a && b)");
        assert_eq!(
            parse_str("//go:build a || b && c").to_string(),
            "a || (b && c)"
        );
    }

    #[test]
    fn parses_plus_build() {
        // "// +build linux,386 darwin" => (linux && 386) || darwin
        assert_eq!(
            parse_str("// +build linux,386 darwin").to_string(),
            "(linux && 386) || darwin"
        );
        assert_eq!(parse_str("//+build !windows").to_string(), "!windows");
    }

    #[test]
    fn go_version_examples() {
        assert_eq!(
            go_version(&parse_str("//go:build linux && go1.22")),
            "go1.22"
        );
        assert_eq!(
            go_version(&parse_str(
                "//go:build (linux && go1.22) || (windows && go1.20)"
            )),
            "go1.20"
        );
        assert_eq!(go_version(&parse_str("//go:build linux")), "");
        assert_eq!(
            go_version(&parse_str("//go:build linux || (windows && go1.22)")),
            ""
        );
        assert_eq!(go_version(&parse_str("//go:build !go1.22")), "");
        assert_eq!(go_version(&parse_str("//go:build go1")), "go1");
    }

    #[test]
    fn evaluates() {
        let x = parse_str("//go:build linux && (amd64 || arm64)");
        assert!(x.eval(|t| matches!(t, "linux" | "amd64")));
        assert!(!x.eval(|t| t == "linux"));
        assert!(!x.eval(|t| matches!(t, "amd64" | "arm64")));
    }

    #[test]
    fn round_trips_to_plus_build() {
        let x = parse_str("//go:build (linux && 386) || (darwin && !cgo)");
        let lines = plus_build_lines(&x).expect("plus build lines");
        assert_eq!(lines, vec!["// +build linux,386 darwin,!cgo"]);
    }

    #[test]
    fn rejects_non_constraint_and_syntax_errors() {
        assert_eq!(parse("// not a constraint"), Err(Error::NotConstraint));
        assert!(matches!(parse("//go:build a &&"), Err(Error::Syntax(_))));
        assert!(matches!(parse("//go:build (a"), Err(Error::Syntax(_))));
        assert!(matches!(parse("//go:build !!a"), Err(Error::Syntax(_))));
    }
}
