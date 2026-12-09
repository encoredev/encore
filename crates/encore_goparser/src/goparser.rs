//! A recursive-descent parser for Go source, ported faithfully from the
//! official `go/parser/parser.go` (Go 1.25). It builds the typed AST in
//! [`crate::goast`] on top of the existing Rust scanner and token machinery,
//! reproducing Go's comment attachment, error messages, and error recovery so
//! the serialized output matches `go/parser` exactly.

use std::borrow::Cow;

use crate::goast::*;
use crate::parser::{Mode, ParseError};
use crate::scanner::{Mode as ScanMode, Scanner};
use crate::token::{File, FileSet, NO_POS, Pos, Token as Tk};
use serde_json::Value;

/// Deepest nesting we're willing to recurse during parsing (matches go/parser).
const MAX_NEST_LEV: i32 = 100_000;

// parseSimpleStmt modes.
const BASIC: i32 = 0;
const LABEL_OK: i32 = 1;
const RANGE_OK: i32 = 2;

/// Which spec production a `GenDecl` body parses (Go uses a function value).
#[derive(Clone, Copy)]
enum SpecKind {
    Import,
    Value,
    Type,
}

/// A parameter under construction, mirroring go/parser's internal `field`.
struct ParamField {
    name: Option<Ident>,
    typ: Option<Expr>,
}

struct Parser<'a> {
    file: File,
    scanner: Scanner<'a>,
    scan_err_seen: usize,
    errors: Vec<ParseError>,
    mode: Mode,

    // Comments.
    comments: Vec<CommentGroup>,
    lead_comment: Option<CommentGroup>,
    line_comment: Option<CommentGroup>,
    top: bool,
    go_version: String,

    // Look-ahead token.
    pos: Pos,
    tok: Tk,
    /// The token's text, borrowed from the source (see [`Scanner::scan`]).
    lit: Cow<'a, str>,

    // Error recovery.
    sync_pos: Pos,
    sync_cnt: i32,

    // Non-syntactic control.
    expr_lev: i32,
    in_rhs: bool,

    imports: Vec<ImportSpec>,
    nest_lev: i32,
    bailout: bool,
}

// ----------------------------------------------------------------------------
// Token sets used for error recovery.

fn tok_stmt_start(t: Tk) -> bool {
    matches!(
        t,
        Tk::Break
            | Tk::Const
            | Tk::Continue
            | Tk::Defer
            | Tk::Fallthrough
            | Tk::For
            | Tk::Go
            | Tk::Goto
            | Tk::If
            | Tk::Return
            | Tk::Select
            | Tk::Switch
            | Tk::Type
            | Tk::Var
    )
}

fn tok_decl_start(t: Tk) -> bool {
    matches!(t, Tk::Import | Tk::Const | Tk::Type | Tk::Var)
}

fn tok_expr_end(t: Tk) -> bool {
    matches!(
        t,
        Tk::Comma | Tk::Colon | Tk::Semicolon | Tk::Rparen | Tk::Rbrack | Tk::Rbrace
    )
}

/// Strip enclosing `ParenExpr` layers, consuming the value (`ast.Unparen`).
fn unparen_owned(mut e: Expr) -> Expr {
    while let Expr::Paren(p) = e {
        e = *p.x;
    }
    e
}

/// `packIndexExpr` returns `x[expr0]` or `x[expr0, ...]`.
fn pack_index_expr(x: Expr, lbrack: Pos, exprs: Vec<Expr>, rbrack: Pos) -> Expr {
    match exprs.len() {
        0 => unreachable!("packIndexExpr with empty expr slice"),
        1 => Expr::Index(IndexExpr {
            x: Box::new(x),
            lbrack,
            index: Box::new(exprs.into_iter().next().unwrap()),
            rbrack,
        }),
        _ => Expr::IndexList(IndexListExpr {
            x: Box::new(x),
            lbrack,
            indices: exprs,
            rbrack,
        }),
    }
}

/// `isTypeElem` reports whether x is a (possibly parenthesized) type element.
fn is_type_elem(x: &Expr) -> bool {
    match x {
        Expr::Array(_)
        | Expr::Struct(_)
        | Expr::Func(_)
        | Expr::Interface(_)
        | Expr::Map(_)
        | Expr::Chan(_) => true,
        Expr::Binary(b) => is_type_elem(&b.x) || is_type_elem(&b.y),
        Expr::Unary(u) => u.op == Tk::Tilde,
        Expr::Paren(p) => is_type_elem(&p.x),
        _ => false,
    }
}

/// `extractName` splits x into `(name, expr)` if syntactically `x` can be
/// written as `name expr`. See go/parser for the full table of cases.
fn extract_name(x: Expr, force: bool) -> (Option<Ident>, Option<Expr>) {
    match x {
        Expr::Ident(id) => (Some(id), None),
        Expr::Binary(b) => match b.op {
            Tk::Mul => {
                let is_ident = matches!(&*b.x, Expr::Ident(_));
                if is_ident && (force || is_type_elem(&b.y)) {
                    let name = match *b.x {
                        Expr::Ident(id) => id,
                        _ => unreachable!(),
                    };
                    let star = Expr::Star(StarExpr {
                        star: b.op_pos,
                        x: b.y,
                    });
                    (Some(name), Some(star))
                } else {
                    (None, Some(Expr::Binary(b)))
                }
            }
            Tk::Or => {
                let op_pos = b.op_pos;
                let op = b.op;
                let y = b.y;
                let force2 = force || is_type_elem(&y);
                let (rname, rlhs) = extract_name(*b.x, force2);
                match (rname, rlhs) {
                    (Some(name), Some(lhs)) => {
                        let nb = Expr::Binary(BinaryExpr {
                            x: Box::new(lhs),
                            op_pos,
                            op,
                            y,
                        });
                        (Some(name), Some(nb))
                    }
                    (Some(name), None) => {
                        let orig = Expr::Binary(BinaryExpr {
                            x: Box::new(Expr::Ident(name)),
                            op_pos,
                            op,
                            y,
                        });
                        (None, Some(orig))
                    }
                    (None, Some(lhs)) => {
                        let orig = Expr::Binary(BinaryExpr {
                            x: Box::new(lhs),
                            op_pos,
                            op,
                            y,
                        });
                        (None, Some(orig))
                    }
                    (None, None) => unreachable!(),
                }
            }
            _ => (None, Some(Expr::Binary(b))),
        },
        Expr::Call(c) => {
            let is_ident = matches!(&*c.fun, Expr::Ident(_));
            if is_ident
                && c.args.len() == 1
                && c.ellipsis == NO_POS
                && (force || is_type_elem(&c.args[0]))
            {
                let name = match *c.fun {
                    Expr::Ident(id) => id,
                    _ => unreachable!(),
                };
                let arg0 = c.args.into_iter().next().unwrap();
                let paren = Expr::Paren(ParenExpr {
                    lparen: c.lparen,
                    x: Box::new(arg0),
                    rparen: c.rparen,
                });
                (Some(name), Some(paren))
            } else {
                (None, Some(Expr::Call(c)))
            }
        }
        other => (None, Some(other)),
    }
}

impl<'a> Parser<'a> {
    fn new(file: File, src: &'a [u8], mode: Mode) -> Self {
        let scanner = Scanner::new(file.clone(), src, ScanMode::SCAN_COMMENTS);
        let mut p = Parser {
            file,
            scanner,
            scan_err_seen: 0,
            errors: Vec::new(),
            mode,
            comments: Vec::new(),
            lead_comment: None,
            line_comment: None,
            top: true,
            go_version: String::new(),
            pos: NO_POS,
            tok: Tk::Illegal,
            lit: Cow::Borrowed(""),
            sync_pos: NO_POS,
            sync_cnt: 0,
            expr_lev: 0,
            in_rhs: false,
            imports: Vec::new(),
            nest_lev: 0,
            bailout: false,
        };
        p.next();
        p
    }

    fn into_errors(self) -> Vec<ParseError> {
        self.errors
    }

    // ------------------------------------------------------------------
    // Scanning, comments, and errors.

    fn drain_scanner_errors(&mut self) {
        let new: Vec<crate::scanner::Error> = {
            let errs = self.scanner.errors();
            if self.scan_err_seen >= errs.len() {
                return;
            }
            errs[self.scan_err_seen..].to_vec()
        };
        self.scan_err_seen += new.len();
        for e in new {
            self.errors.push(ParseError {
                position: e.position,
                message: e.message,
            });
        }
    }

    fn next0(&mut self) {
        if self.bailout {
            self.tok = Tk::Eof;
            self.lit = Cow::Borrowed("");
            return;
        }
        loop {
            let (pos, tok, lit) = self.scanner.scan();
            self.pos = pos;
            self.tok = tok;
            self.lit = lit;
            self.drain_scanner_errors();
            if self.tok == Tk::Comment {
                if self.top
                    && self.lit.starts_with("//go:build")
                    && let Ok(expr) = crate::constraint::parse(&self.lit)
                {
                    self.go_version = crate::constraint::go_version(&expr);
                }
                if !self.mode.contains(Mode::PARSE_COMMENTS) {
                    continue;
                }
            } else {
                self.top = false;
            }
            break;
        }
    }

    fn line_for(&self, pos: Pos) -> i32 {
        self.file.unadjusted_line(pos)
    }

    fn consume_comment(&mut self) -> (Comment, i32) {
        let mut endline = self.line_for(self.pos);
        if self.lit.as_bytes().get(1) == Some(&b'*') {
            for b in self.lit.bytes() {
                if b == b'\n' {
                    endline += 1;
                }
            }
        }
        let comment = Comment {
            slash: self.pos,
            text: self.lit.as_ref().to_owned(),
        };
        self.next0();
        (comment, endline)
    }

    fn consume_comment_group(&mut self, n: i32) -> (CommentGroup, i32) {
        let mut list = Vec::new();
        let mut endline = self.line_for(self.pos);
        while self.tok == Tk::Comment && self.line_for(self.pos) <= endline + n {
            let (c, el) = self.consume_comment();
            endline = el;
            list.push(c);
        }
        let group = CommentGroup { list };
        self.comments.push(group.clone());
        (group, endline)
    }

    fn next(&mut self) {
        if self.bailout {
            self.tok = Tk::Eof;
            return;
        }
        self.lead_comment = None;
        self.line_comment = None;
        let prev = self.pos;
        self.next0();

        if self.tok == Tk::Comment {
            let mut comment: Option<CommentGroup> = None;
            let mut endline: i32;

            if self.line_for(self.pos) == self.line_for(prev) {
                let (c, el) = self.consume_comment_group(0);
                endline = el;
                comment = Some(c);
                if self.line_for(self.pos) != endline
                    || self.tok == Tk::Semicolon
                    || self.tok == Tk::Eof
                {
                    self.line_comment = comment.clone();
                }
            }

            endline = -1;
            while self.tok == Tk::Comment {
                let (c, el) = self.consume_comment_group(1);
                comment = Some(c);
                endline = el;
            }

            if endline + 1 == self.line_for(self.pos) {
                self.lead_comment = comment;
            }
        }
    }

    fn error(&mut self, pos: Pos, msg: impl Into<String>) {
        if self.bailout {
            return;
        }
        let epos = self.file_position(pos);
        if !self.mode.contains(Mode::ALL_ERRORS) {
            let n = self.errors.len();
            if n > 0 && self.errors[n - 1].position.line == epos.line {
                return;
            }
            if n > 10 {
                self.bailout = true;
                self.tok = Tk::Eof;
                return;
            }
        }
        self.errors.push(ParseError {
            position: epos,
            message: msg.into(),
        });
    }

    /// Errors record positions via `fset.Position`, which (unlike the raw file)
    /// yields a zero position for out-of-range `pos`. Errors always use valid
    /// in-range positions, so the file's own table is sufficient here.
    fn file_position(&self, pos: Pos) -> crate::token::Position {
        self.file.position(pos)
    }

    fn error_expected(&mut self, pos: Pos, msg: &str) {
        let mut m = format!("expected {msg}");
        if pos == self.pos {
            if self.tok == Tk::Semicolon && self.lit == "\n" {
                m.push_str(", found newline");
            } else if self.tok.is_literal() {
                m.push_str(&format!(", found {}", self.lit));
            } else {
                m.push_str(&format!(", found '{}'", self.tok.as_str()));
            }
        }
        self.error(pos, m);
    }

    fn expect(&mut self, tok: Tk) -> Pos {
        let pos = self.pos;
        if self.tok != tok {
            self.error_expected(pos, &format!("'{}'", tok.as_str()));
        }
        self.next();
        pos
    }

    fn expect2(&mut self, tok: Tk) -> Pos {
        let pos = if self.tok == tok {
            self.pos
        } else {
            self.error_expected(self.pos, &format!("'{}'", tok.as_str()));
            NO_POS
        };
        self.next();
        pos
    }

    fn expect_closing(&mut self, tok: Tk, context: &str) -> Pos {
        if self.tok != tok && self.tok == Tk::Semicolon && self.lit == "\n" {
            self.error(self.pos, format!("missing ',' before newline in {context}"));
            self.next();
        }
        self.expect(tok)
    }

    fn expect_semi(&mut self) -> Option<CommentGroup> {
        if self.tok != Tk::Rparen && self.tok != Tk::Rbrace {
            match self.tok {
                Tk::Comma => {
                    self.error_expected(self.pos, "';'");
                    self.consume_semi()
                }
                Tk::Semicolon => self.consume_semi(),
                _ => {
                    self.error_expected(self.pos, "';'");
                    self.advance(tok_stmt_start);
                    None
                }
            }
        } else {
            None
        }
    }

    fn consume_semi(&mut self) -> Option<CommentGroup> {
        if self.lit == ";" {
            // explicit semicolon: use following comments
            self.next();
            self.line_comment.clone()
        } else {
            // artificial semicolon: use preceding comments
            let comment = self.line_comment.clone();
            self.next();
            comment
        }
    }

    fn at_comma(&mut self, context: &str, follow: Tk) -> bool {
        if self.tok == Tk::Comma {
            return true;
        }
        if self.tok != follow {
            let mut msg = "missing ','".to_string();
            if self.tok == Tk::Semicolon && self.lit == "\n" {
                msg.push_str(" before newline");
            }
            self.error(self.pos, format!("{msg} in {context}"));
            return true;
        }
        false
    }

    fn advance(&mut self, to: fn(Tk) -> bool) {
        while self.tok != Tk::Eof {
            if to(self.tok) {
                if self.pos == self.sync_pos && self.sync_cnt < 10 {
                    self.sync_cnt += 1;
                    return;
                }
                if self.pos.0 > self.sync_pos.0 {
                    self.sync_pos = self.pos;
                    self.sync_cnt = 0;
                    return;
                }
            }
            self.next();
        }
    }

    fn safe_pos(&self, pos: Pos) -> Pos {
        let base = self.file.base();
        let size = self.file.size();
        if pos.0 < base || pos.0 > base + size {
            Pos(base + size)
        } else {
            pos
        }
    }

    fn inc_nest_lev(&mut self) {
        self.nest_lev += 1;
        if self.nest_lev > MAX_NEST_LEV {
            self.error(self.pos, "exceeded max nesting depth");
            self.bailout = true;
            self.tok = Tk::Eof;
        }
    }

    fn dec_nest_lev(&mut self) {
        self.nest_lev -= 1;
    }

    // ------------------------------------------------------------------
    // Identifiers and lists.

    fn parse_ident(&mut self) -> Ident {
        let pos = self.pos;
        let name = if self.tok == Tk::Ident {
            let name = self.lit.as_ref().to_owned();
            self.next();
            name
        } else {
            self.expect(Tk::Ident);
            "_".to_string()
        };
        Ident {
            name_pos: pos,
            name,
        }
    }

    fn parse_ident_list(&mut self) -> Vec<Ident> {
        let mut list = vec![self.parse_ident()];
        while self.tok == Tk::Comma {
            self.next();
            list.push(self.parse_ident());
        }
        list
    }

    fn parse_expr_list(&mut self) -> Vec<Expr> {
        let mut list = vec![self.parse_expr()];
        while self.tok == Tk::Comma {
            self.next();
            list.push(self.parse_expr());
        }
        list
    }

    fn parse_list(&mut self, in_rhs: bool) -> Vec<Expr> {
        let old = self.in_rhs;
        self.in_rhs = in_rhs;
        let list = self.parse_expr_list();
        self.in_rhs = old;
        list
    }

    // ------------------------------------------------------------------
    // Types.

    fn parse_type(&mut self) -> Expr {
        match self.try_ident_or_type() {
            Some(t) => t,
            None => {
                let pos = self.pos;
                self.error_expected(pos, "type");
                self.advance(tok_expr_end);
                Expr::Bad(BadExpr {
                    from: pos,
                    to: self.pos,
                })
            }
        }
    }

    fn parse_qualified_ident(&mut self, ident: Option<Ident>) -> Expr {
        let typ = self.parse_type_name(ident);
        if self.tok == Tk::Lbrack {
            self.parse_type_instance(typ)
        } else {
            typ
        }
    }

    fn parse_type_name(&mut self, ident: Option<Ident>) -> Expr {
        let ident = ident.unwrap_or_else(|| self.parse_ident());
        if self.tok == Tk::Period {
            self.next();
            let sel = self.parse_ident();
            return Expr::Selector(SelectorExpr {
                x: Box::new(Expr::Ident(ident)),
                sel,
            });
        }
        Expr::Ident(ident)
    }

    fn parse_array_type(&mut self, lbrack: Pos, len: Option<Expr>) -> Expr {
        let mut len = len;
        if len.is_none() {
            self.expr_lev += 1;
            if self.tok == Tk::Ellipsis {
                len = Some(Expr::Ellipsis(Ellipsis {
                    ellipsis: self.pos,
                    elt: None,
                }));
                self.next();
            } else if self.tok != Tk::Rbrack {
                len = Some(self.parse_rhs());
            }
            self.expr_lev -= 1;
        }
        if self.tok == Tk::Comma {
            self.error(self.pos, "unexpected comma; expecting ]");
            self.next();
        }
        self.expect(Tk::Rbrack);
        let elt = self.parse_type();
        Expr::Array(ArrayType {
            lbrack,
            len: len.map(Box::new),
            elt: Box::new(elt),
        })
    }

    fn parse_array_field_or_type_instance(&mut self, x: Ident) -> (Option<Ident>, Expr) {
        let lbrack = self.expect(Tk::Lbrack);
        let mut trailing_comma = NO_POS;
        let mut args: Vec<Expr> = Vec::new();
        if self.tok != Tk::Rbrack {
            self.expr_lev += 1;
            args.push(self.parse_rhs());
            while self.tok == Tk::Comma {
                let comma = self.pos;
                self.next();
                if self.tok == Tk::Rbrack {
                    trailing_comma = comma;
                    break;
                }
                args.push(self.parse_rhs());
            }
            self.expr_lev -= 1;
        }
        let rbrack = self.expect(Tk::Rbrack);

        if args.is_empty() {
            let elt = self.parse_type();
            return (
                Some(x),
                Expr::Array(ArrayType {
                    lbrack,
                    len: None,
                    elt: Box::new(elt),
                }),
            );
        }

        if args.len() == 1
            && let Some(elt) = self.try_ident_or_type()
        {
            if trailing_comma.is_valid() {
                self.error(trailing_comma, "unexpected comma; expecting ]");
            }
            let len = args.pop().unwrap();
            return (
                Some(x),
                Expr::Array(ArrayType {
                    lbrack,
                    len: Some(Box::new(len)),
                    elt: Box::new(elt),
                }),
            );
        }

        (None, pack_index_expr(Expr::Ident(x), lbrack, args, rbrack))
    }

    fn parse_field_decl(&mut self) -> Field {
        let doc = self.lead_comment.clone();
        let mut names: Vec<Ident> = Vec::new();
        let typ: Option<Expr>;
        match self.tok {
            Tk::Ident => {
                let name = self.parse_ident();
                if matches!(
                    self.tok,
                    Tk::Period | Tk::String | Tk::Semicolon | Tk::Rbrace
                ) {
                    if self.tok == Tk::Period {
                        typ = Some(self.parse_qualified_ident(Some(name)));
                    } else {
                        typ = Some(Expr::Ident(name));
                    }
                } else {
                    names.push(name);
                    while self.tok == Tk::Comma {
                        self.next();
                        names.push(self.parse_ident());
                    }
                    if names.len() == 1 && self.tok == Tk::Lbrack {
                        let nm = names.pop().unwrap();
                        let (nm_out, ty) = self.parse_array_field_or_type_instance(nm);
                        typ = Some(ty);
                        if let Some(nm) = nm_out {
                            names.push(nm);
                        }
                    } else {
                        typ = Some(self.parse_type());
                    }
                }
            }
            Tk::Mul => {
                let star = self.pos;
                self.next();
                let base = if self.tok == Tk::Lparen {
                    self.error(self.pos, "cannot parenthesize embedded type");
                    self.next();
                    let b = self.parse_qualified_ident(None);
                    if self.tok == Tk::Rparen {
                        self.next();
                    }
                    b
                } else {
                    self.parse_qualified_ident(None)
                };
                typ = Some(Expr::Star(StarExpr {
                    star,
                    x: Box::new(base),
                }));
            }
            Tk::Lparen => {
                self.error(self.pos, "cannot parenthesize embedded type");
                self.next();
                if self.tok == Tk::Mul {
                    let star = self.pos;
                    self.next();
                    let inner = self.parse_qualified_ident(None);
                    typ = Some(Expr::Star(StarExpr {
                        star,
                        x: Box::new(inner),
                    }));
                } else {
                    typ = Some(self.parse_qualified_ident(None));
                }
                if self.tok == Tk::Rparen {
                    self.next();
                }
            }
            _ => {
                let pos = self.pos;
                self.error_expected(pos, "field name or embedded type");
                self.advance(tok_expr_end);
                typ = Some(Expr::Bad(BadExpr {
                    from: pos,
                    to: self.pos,
                }));
            }
        }

        let mut tag: Option<BasicLit> = None;
        if self.tok == Tk::String {
            tag = Some(BasicLit {
                value_pos: self.pos,
                value_end: self.scanner.end(),
                kind: self.tok,
                value: self.lit.as_ref().to_owned(),
            });
            self.next();
        }

        let comment = self.expect_semi();
        Field {
            doc,
            names,
            typ,
            tag,
            comment,
        }
    }

    fn parse_struct_type(&mut self) -> Expr {
        let pos = self.expect(Tk::Struct);
        let lbrace = self.expect(Tk::Lbrace);
        let mut list: Vec<Field> = Vec::new();
        while matches!(self.tok, Tk::Ident | Tk::Mul | Tk::Lparen) {
            list.push(self.parse_field_decl());
        }
        let rbrace = self.expect(Tk::Rbrace);
        Expr::Struct(StructType {
            struct_pos: pos,
            fields: FieldList {
                opening: lbrace,
                list,
                closing: rbrace,
            },
            incomplete: false,
        })
    }

    fn parse_pointer_type(&mut self) -> Expr {
        let star = self.expect(Tk::Mul);
        let base = self.parse_type();
        Expr::Star(StarExpr {
            star,
            x: Box::new(base),
        })
    }

    fn parse_dots_type(&mut self) -> Expr {
        let pos = self.expect(Tk::Ellipsis);
        let elt = self.parse_type();
        Expr::Ellipsis(Ellipsis {
            ellipsis: pos,
            elt: Some(Box::new(elt)),
        })
    }

    fn parse_param_decl(&mut self, name: Option<Ident>, type_sets_ok: bool) -> ParamField {
        let mut f = ParamField {
            name: None,
            typ: None,
        };
        let ptok = self.tok;
        let mut name = name;
        if name.is_some() {
            self.tok = Tk::Ident;
        } else if type_sets_ok && self.tok == Tk::Tilde {
            let t = self.embedded_elem(None);
            return ParamField {
                name: None,
                typ: Some(t),
            };
        }

        match self.tok {
            Tk::Ident => {
                if let Some(n) = name.take() {
                    f.name = Some(n);
                    self.tok = ptok;
                } else {
                    f.name = Some(self.parse_ident());
                }
                match self.tok {
                    Tk::Ident
                    | Tk::Mul
                    | Tk::Arrow
                    | Tk::Func
                    | Tk::Chan
                    | Tk::Map
                    | Tk::Struct
                    | Tk::Interface
                    | Tk::Lparen => {
                        f.typ = Some(self.parse_type());
                    }
                    Tk::Lbrack => {
                        let nm = f.name.take().unwrap();
                        let (nm_out, ty) = self.parse_array_field_or_type_instance(nm);
                        f.name = nm_out;
                        f.typ = Some(ty);
                    }
                    Tk::Ellipsis => {
                        f.typ = Some(self.parse_dots_type());
                        return f;
                    }
                    Tk::Period => {
                        let nm = f.name.take().unwrap();
                        f.typ = Some(self.parse_qualified_ident(Some(nm)));
                        f.name = None;
                    }
                    Tk::Tilde if type_sets_ok => {
                        f.typ = Some(self.embedded_elem(None));
                        return f;
                    }
                    Tk::Or if type_sets_ok => {
                        let nm = f.name.take();
                        f.typ = Some(self.embedded_elem(nm.map(Expr::Ident)));
                        f.name = None;
                        return f;
                    }
                    _ => {}
                }
            }
            Tk::Mul
            | Tk::Arrow
            | Tk::Func
            | Tk::Lbrack
            | Tk::Chan
            | Tk::Map
            | Tk::Struct
            | Tk::Interface
            | Tk::Lparen => {
                f.typ = Some(self.parse_type());
            }
            Tk::Ellipsis => {
                f.typ = Some(self.parse_dots_type());
                return f;
            }
            _ => {
                self.error_expected(self.pos, "')'");
                self.advance(tok_expr_end);
            }
        }

        if type_sets_ok && self.tok == Tk::Or && f.typ.is_some() {
            let t = f.typ.take().unwrap();
            f.typ = Some(self.embedded_elem(Some(t)));
        }
        f
    }

    fn parse_parameter_list(
        &mut self,
        name0: Option<Ident>,
        typ0: Option<Expr>,
        closing: Tk,
        dddok: bool,
    ) -> Vec<Field> {
        let tparams = closing == Tk::Rbrack;

        let mut pos0 = self.pos;
        if let Some(n) = &name0 {
            pos0 = n.pos();
        } else if let Some(t) = &typ0 {
            pos0 = t.pos();
        }

        let mut list: Vec<ParamField> = Vec::new();
        let mut named = 0i32;
        let mut typed = 0i32;

        let mut name0 = name0;
        let mut typ0 = typ0;
        loop {
            let cont = name0.is_some() || (self.tok != closing && self.tok != Tk::Eof);
            if !cont {
                break;
            }
            let par: ParamField = if let Some(t0) = typ0.take() {
                let t0 = if tparams {
                    self.embedded_elem(Some(t0))
                } else {
                    t0
                };
                ParamField {
                    name: name0.take(),
                    typ: Some(t0),
                }
            } else {
                self.parse_param_decl(name0.take(), tparams)
            };
            name0 = None;
            typ0 = None;
            if par.name.is_some() || par.typ.is_some() {
                let has_name = par.name.is_some();
                let has_typ = par.typ.is_some();
                list.push(par);
                if has_name && has_typ {
                    named += 1;
                }
                if has_typ {
                    typed += 1;
                }
            }
            if !self.at_comma("parameter list", closing) {
                break;
            }
            self.next();
        }

        if list.is_empty() {
            return Vec::new();
        }

        let had_own_typ: Vec<bool> = list.iter().map(|p| p.typ.is_some()).collect();

        if named == 0 {
            for par in list.iter_mut() {
                if let Some(name_as_typ) = par.name.take() {
                    par.typ = Some(Expr::Ident(name_as_typ));
                }
            }
            if tparams {
                let (err_pos, msg);
                if named == typed {
                    err_pos = self.pos;
                    msg = "missing type constraint".to_string();
                } else {
                    err_pos = pos0;
                    let mut m = "missing type parameter name".to_string();
                    if list.len() == 1 {
                        m.push_str(" or invalid array length");
                    }
                    msg = m;
                }
                self.error(err_pos, msg);
            }
        } else if named != list.len() as i32 {
            let mut err_pos = NO_POS;
            let mut typ: Option<Expr> = None;
            let n = list.len();
            for i in 0..n {
                let idx = n - i - 1;
                if let Some(t) = list[idx].typ.clone() {
                    typ = Some(t);
                    if list[idx].name.is_none() {
                        let ep = list[idx].typ.as_ref().unwrap().pos();
                        err_pos = ep;
                        list[idx].name = Some(Ident {
                            name_pos: ep,
                            name: "_".to_string(),
                        });
                    }
                } else if let Some(t) = typ.clone() {
                    list[idx].typ = Some(t);
                } else {
                    let ep = list[idx].name.as_ref().unwrap().pos();
                    err_pos = ep;
                    list[idx].typ = Some(Expr::Bad(BadExpr {
                        from: ep,
                        to: self.pos,
                    }));
                }
            }
            if err_pos.is_valid() {
                let msg;
                if named == typed {
                    err_pos = self.pos;
                    msg = if tparams {
                        "missing type constraint"
                    } else {
                        "missing parameter type"
                    }
                    .to_string();
                } else if tparams {
                    let mut m = "missing type parameter name".to_string();
                    if list.len() == 1 {
                        m.push_str(" or invalid array length");
                    }
                    msg = m;
                } else {
                    msg = "missing parameter name".to_string();
                }
                self.error(err_pos, msg);
            }
        }

        // check use of ...
        let mut first = true;
        for i in 0..list.len() {
            let is_ellipsis = matches!(&list[i].typ, Some(Expr::Ellipsis(_)));
            if is_ellipsis && (!dddok || i + 1 < list.len()) {
                let ell_pos = match &list[i].typ {
                    Some(Expr::Ellipsis(e)) => e.ellipsis,
                    _ => NO_POS,
                };
                if first {
                    first = false;
                    if dddok {
                        self.error(ell_pos, "can only use ... with final parameter");
                    } else {
                        self.error(ell_pos, "invalid use of ...");
                    }
                }
                let (fp, tp) = match &list[i].typ {
                    Some(e) => (e.pos(), e.end()),
                    None => (NO_POS, NO_POS),
                };
                list[i].typ = Some(Expr::Bad(BadExpr { from: fp, to: tp }));
            }
        }

        let mut params: Vec<Field> = Vec::new();
        if named == 0 {
            for par in list {
                params.push(Field {
                    doc: None,
                    names: Vec::new(),
                    typ: par.typ,
                    tag: None,
                    comment: None,
                });
            }
            return params;
        }

        // Group consecutive parameters that share the same (pointer-identical)
        // type into a single field, replicating go/parser's grouping by tracking
        // type-identity groups computed right-to-left.
        let n = list.len();
        let mut groups = vec![0usize; n];
        let mut gc = 0usize;
        let mut running: Option<usize> = None;
        for i in (0..n).rev() {
            if had_own_typ[i] {
                gc += 1;
                running = Some(gc);
                groups[i] = gc;
            } else if let Some(g) = running {
                groups[i] = g;
            } else {
                gc += 1;
                groups[i] = gc;
            }
        }

        let mut i = 0usize;
        while i < n {
            let g = groups[i];
            let typ = list[i].typ.clone();
            let mut names = Vec::new();
            let mut j = i;
            while j < n && groups[j] == g {
                let name = list[j].name.clone().unwrap_or(Ident {
                    name_pos: NO_POS,
                    name: "_".to_string(),
                });
                names.push(name);
                j += 1;
            }
            params.push(Field {
                doc: None,
                names,
                typ,
                tag: None,
                comment: None,
            });
            i = j;
        }
        params
    }

    fn parse_type_parameters(&mut self) -> Option<FieldList> {
        let lbrack = self.expect(Tk::Lbrack);
        let mut list: Vec<Field> = Vec::new();
        if self.tok != Tk::Rbrack {
            list = self.parse_parameter_list(None, None, Tk::Rbrack, false);
        }
        let rbrack = self.expect(Tk::Rbrack);
        if list.is_empty() {
            self.error(rbrack, "empty type parameter list");
            return None;
        }
        Some(FieldList {
            opening: lbrack,
            list,
            closing: rbrack,
        })
    }

    fn parse_parameters(&mut self, result: bool) -> Option<FieldList> {
        if !result || self.tok == Tk::Lparen {
            let lparen = self.expect(Tk::Lparen);
            let mut list: Vec<Field> = Vec::new();
            if self.tok != Tk::Rparen {
                list = self.parse_parameter_list(None, None, Tk::Rparen, !result);
            }
            let rparen = self.expect(Tk::Rparen);
            return Some(FieldList {
                opening: lparen,
                list,
                closing: rparen,
            });
        }

        if let Some(typ) = self.try_ident_or_type() {
            let list = vec![Field {
                doc: None,
                names: Vec::new(),
                typ: Some(typ),
                tag: None,
                comment: None,
            }];
            return Some(FieldList {
                opening: NO_POS,
                list,
                closing: NO_POS,
            });
        }

        None
    }

    fn parse_func_type(&mut self) -> FuncType {
        let pos = self.expect(Tk::Func);
        if self.tok == Tk::Lbrack {
            let tparams = self.parse_type_parameters();
            if let Some(tp) = &tparams {
                self.error(tp.opening, "function type must have no type parameters");
            }
        }
        let params = self.parse_parameters(false);
        let results = self.parse_parameters(true);
        FuncType {
            func: pos,
            type_params: None,
            params,
            results,
        }
    }

    fn parse_method_spec(&mut self) -> Field {
        let doc = self.lead_comment.clone();
        let mut idents: Vec<Ident> = Vec::new();
        let typ: Option<Expr>;
        let x = self.parse_type_name(None);
        match x {
            Expr::Ident(ident) => {
                if self.tok == Tk::Lbrack {
                    let lbrack = self.pos;
                    self.next();
                    self.expr_lev += 1;
                    let x2 = self.parse_expr();
                    self.expr_lev -= 1;
                    let is_name0 = matches!(&x2, Expr::Ident(_));
                    if is_name0 && self.tok != Tk::Comma && self.tok != Tk::Rbrack {
                        let name0 = match x2 {
                            Expr::Ident(n) => n,
                            _ => unreachable!(),
                        };
                        let _ = self.parse_parameter_list(Some(name0), None, Tk::Rbrack, false);
                        let _ = self.expect(Tk::Rbrack);
                        self.error(lbrack, "interface method must have no type parameters");
                        let params = self.parse_parameters(false);
                        let results = self.parse_parameters(true);
                        idents = vec![ident];
                        typ = Some(Expr::Func(FuncType {
                            func: NO_POS,
                            type_params: None,
                            params,
                            results,
                        }));
                    } else {
                        let mut elist: Vec<Expr> = vec![x2];
                        if self.at_comma("type argument list", Tk::Rbrack) {
                            self.expr_lev += 1;
                            self.next();
                            while self.tok != Tk::Rbrack && self.tok != Tk::Eof {
                                elist.push(self.parse_type());
                                if !self.at_comma("type argument list", Tk::Rbrack) {
                                    break;
                                }
                                self.next();
                            }
                            self.expr_lev -= 1;
                        }
                        let rbrack = self.expect_closing(Tk::Rbrack, "type argument list");
                        typ = Some(pack_index_expr(Expr::Ident(ident), lbrack, elist, rbrack));
                    }
                } else if self.tok == Tk::Lparen {
                    let params = self.parse_parameters(false);
                    let results = self.parse_parameters(true);
                    idents = vec![ident];
                    typ = Some(Expr::Func(FuncType {
                        func: NO_POS,
                        type_params: None,
                        params,
                        results,
                    }));
                } else {
                    typ = Some(Expr::Ident(ident));
                }
            }
            other => {
                let mut t = other;
                if self.tok == Tk::Lbrack {
                    t = self.parse_type_instance(t);
                }
                typ = Some(t);
            }
        }

        Field {
            doc,
            names: idents,
            typ,
            tag: None,
            comment: None,
        }
    }

    fn embedded_elem(&mut self, x: Option<Expr>) -> Expr {
        let mut x = match x {
            Some(x) => x,
            None => self.embedded_term(),
        };
        while self.tok == Tk::Or {
            let op_pos = self.pos;
            self.next();
            let y = self.embedded_term();
            x = Expr::Binary(BinaryExpr {
                x: Box::new(x),
                op_pos,
                op: Tk::Or,
                y: Box::new(y),
            });
        }
        x
    }

    fn embedded_term(&mut self) -> Expr {
        if self.tok == Tk::Tilde {
            let op_pos = self.pos;
            self.next();
            let x = self.parse_type();
            return Expr::Unary(UnaryExpr {
                op_pos,
                op: Tk::Tilde,
                x: Box::new(x),
            });
        }
        match self.try_ident_or_type() {
            Some(t) => t,
            None => {
                let pos = self.pos;
                self.error_expected(pos, "~ term or type");
                self.advance(tok_expr_end);
                Expr::Bad(BadExpr {
                    from: pos,
                    to: self.pos,
                })
            }
        }
    }

    fn parse_interface_type(&mut self) -> Expr {
        let pos = self.expect(Tk::Interface);
        let lbrace = self.expect(Tk::Lbrace);
        let mut list: Vec<Field> = Vec::new();
        loop {
            if self.tok == Tk::Ident {
                let mut f = self.parse_method_spec();
                if f.names.is_empty() {
                    let t = f.typ.take();
                    f.typ = Some(self.embedded_elem(t));
                }
                f.comment = self.expect_semi();
                list.push(f);
            } else if self.tok == Tk::Tilde {
                let typ = self.embedded_elem(None);
                let comment = self.expect_semi();
                list.push(Field {
                    doc: None,
                    names: Vec::new(),
                    typ: Some(typ),
                    tag: None,
                    comment,
                });
            } else if let Some(t) = self.try_ident_or_type() {
                let typ = self.embedded_elem(Some(t));
                let comment = self.expect_semi();
                list.push(Field {
                    doc: None,
                    names: Vec::new(),
                    typ: Some(typ),
                    tag: None,
                    comment,
                });
            } else {
                break;
            }
        }
        let rbrace = self.expect(Tk::Rbrace);
        Expr::Interface(InterfaceType {
            interface: pos,
            methods: FieldList {
                opening: lbrace,
                list,
                closing: rbrace,
            },
            incomplete: false,
        })
    }

    fn parse_map_type(&mut self) -> Expr {
        let pos = self.expect(Tk::Map);
        self.expect(Tk::Lbrack);
        let key = self.parse_type();
        self.expect(Tk::Rbrack);
        let value = self.parse_type();
        Expr::Map(MapType {
            map: pos,
            key: Box::new(key),
            value: Box::new(value),
        })
    }

    fn parse_chan_type(&mut self) -> Expr {
        let pos = self.pos;
        let mut dir = CHAN_SEND | CHAN_RECV;
        let mut arrow = NO_POS;
        if self.tok == Tk::Chan {
            self.next();
            if self.tok == Tk::Arrow {
                arrow = self.pos;
                self.next();
                dir = CHAN_SEND;
            }
        } else {
            arrow = self.expect(Tk::Arrow);
            self.expect(Tk::Chan);
            dir = CHAN_RECV;
        }
        let value = self.parse_type();
        Expr::Chan(ChanType {
            begin: pos,
            arrow,
            dir,
            value: Box::new(value),
        })
    }

    fn parse_type_instance(&mut self, typ: Expr) -> Expr {
        let opening = self.expect(Tk::Lbrack);
        self.expr_lev += 1;
        let mut list: Vec<Expr> = Vec::new();
        while self.tok != Tk::Rbrack && self.tok != Tk::Eof {
            list.push(self.parse_type());
            if !self.at_comma("type argument list", Tk::Rbrack) {
                break;
            }
            self.next();
        }
        self.expr_lev -= 1;
        let closing = self.expect_closing(Tk::Rbrack, "type argument list");
        if list.is_empty() {
            self.error_expected(closing, "type argument list");
            return Expr::Index(IndexExpr {
                x: Box::new(typ),
                lbrack: opening,
                index: Box::new(Expr::Bad(BadExpr {
                    from: Pos(opening.0 + 1),
                    to: closing,
                })),
                rbrack: closing,
            });
        }
        pack_index_expr(typ, opening, list, closing)
    }

    fn try_ident_or_type(&mut self) -> Option<Expr> {
        self.inc_nest_lev();
        let r = self.try_ident_or_type_inner();
        self.dec_nest_lev();
        r
    }

    fn try_ident_or_type_inner(&mut self) -> Option<Expr> {
        match self.tok {
            Tk::Ident => {
                let mut typ = self.parse_type_name(None);
                if self.tok == Tk::Lbrack {
                    typ = self.parse_type_instance(typ);
                }
                Some(typ)
            }
            Tk::Lbrack => {
                let lbrack = self.expect(Tk::Lbrack);
                Some(self.parse_array_type(lbrack, None))
            }
            Tk::Struct => Some(self.parse_struct_type()),
            Tk::Mul => Some(self.parse_pointer_type()),
            Tk::Func => Some(Expr::Func(self.parse_func_type())),
            Tk::Interface => Some(self.parse_interface_type()),
            Tk::Map => Some(self.parse_map_type()),
            Tk::Chan | Tk::Arrow => Some(self.parse_chan_type()),
            Tk::Lparen => {
                let lparen = self.pos;
                self.next();
                let typ = self.parse_type();
                let rparen = self.expect(Tk::Rparen);
                Some(Expr::Paren(ParenExpr {
                    lparen,
                    x: Box::new(typ),
                    rparen,
                }))
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------------
    // Blocks and expressions.

    fn parse_stmt_list(&mut self) -> Vec<Stmt> {
        let mut list = Vec::new();
        while !matches!(self.tok, Tk::Case | Tk::Default | Tk::Rbrace | Tk::Eof) {
            list.push(self.parse_stmt());
        }
        list
    }

    fn parse_block_stmt(&mut self) -> BlockStmt {
        let lbrace = self.expect(Tk::Lbrace);
        let list = self.parse_stmt_list();
        let rbrace = self.expect2(Tk::Rbrace);
        BlockStmt {
            lbrace,
            list,
            rbrace,
        }
    }

    fn parse_body(&mut self) -> BlockStmt {
        self.parse_block_stmt()
    }

    fn parse_func_type_or_lit(&mut self) -> Expr {
        let typ = self.parse_func_type();
        if self.tok != Tk::Lbrace {
            return Expr::Func(typ);
        }
        self.expr_lev += 1;
        let body = self.parse_body();
        self.expr_lev -= 1;
        Expr::FuncLit(FuncLit { typ, body })
    }

    fn parse_operand(&mut self) -> Expr {
        match self.tok {
            Tk::Ident => Expr::Ident(self.parse_ident()),
            Tk::Int | Tk::Float | Tk::Imag | Tk::Char | Tk::String => {
                let x = BasicLit {
                    value_pos: self.pos,
                    value_end: self.scanner.end(),
                    kind: self.tok,
                    value: self.lit.as_ref().to_owned(),
                };
                self.next();
                Expr::BasicLit(x)
            }
            Tk::Lparen => {
                let lparen = self.pos;
                self.next();
                self.expr_lev += 1;
                let x = self.parse_rhs();
                self.expr_lev -= 1;
                let rparen = self.expect(Tk::Rparen);
                Expr::Paren(ParenExpr {
                    lparen,
                    x: Box::new(x),
                    rparen,
                })
            }
            Tk::Func => self.parse_func_type_or_lit(),
            // Go 1.28 (proposal #12854): type-inferred composite literals `{...}`
            // in expression contexts (when not at a control-flow header where `expr_lev < 0`).
            Tk::Lbrace if self.expr_lev >= 0 => self.parse_literal_value(None),
            _ => {
                if let Some(typ) = self.try_ident_or_type() {
                    return typ;
                }
                let pos = self.pos;
                self.error_expected(pos, "operand");
                self.advance(tok_stmt_start);
                Expr::Bad(BadExpr {
                    from: pos,
                    to: self.pos,
                })
            }
        }
    }

    fn parse_selector(&mut self, x: Expr) -> Expr {
        let sel = self.parse_ident();
        Expr::Selector(SelectorExpr {
            x: Box::new(x),
            sel,
        })
    }

    fn parse_type_assertion(&mut self, x: Expr) -> Expr {
        let lparen = self.expect(Tk::Lparen);
        let typ = if self.tok == Tk::Type {
            self.next();
            None
        } else {
            Some(Box::new(self.parse_type()))
        };
        let rparen = self.expect(Tk::Rparen);
        Expr::TypeAssert(TypeAssertExpr {
            x: Box::new(x),
            lparen,
            typ,
            rparen,
        })
    }

    fn parse_index_or_slice_or_instance(&mut self, x: Expr) -> Expr {
        let lbrack = self.expect(Tk::Lbrack);
        if self.tok == Tk::Rbrack {
            self.error_expected(self.pos, "operand");
            let rbrack = self.pos;
            self.next();
            return Expr::Index(IndexExpr {
                x: Box::new(x),
                lbrack,
                index: Box::new(Expr::Bad(BadExpr {
                    from: rbrack,
                    to: rbrack,
                })),
                rbrack,
            });
        }
        self.expr_lev += 1;

        let mut index: [Option<Expr>; 3] = [None, None, None];
        let mut colons: [Pos; 2] = [NO_POS, NO_POS];
        let mut args: Vec<Expr> = Vec::new();
        if self.tok != Tk::Colon {
            index[0] = Some(self.parse_rhs());
        }
        let mut ncolons = 0usize;
        match self.tok {
            Tk::Colon => {
                while self.tok == Tk::Colon && ncolons < 2 {
                    colons[ncolons] = self.pos;
                    ncolons += 1;
                    self.next();
                    if self.tok != Tk::Colon && self.tok != Tk::Rbrack && self.tok != Tk::Eof {
                        index[ncolons] = Some(self.parse_rhs());
                    }
                }
            }
            Tk::Comma => {
                args.push(index[0].take().unwrap());
                while self.tok == Tk::Comma {
                    self.next();
                    if self.tok != Tk::Rbrack && self.tok != Tk::Eof {
                        args.push(self.parse_type());
                    }
                }
            }
            _ => {}
        }

        self.expr_lev -= 1;
        let rbrack = self.expect(Tk::Rbrack);

        if ncolons > 0 {
            let mut slice3 = false;
            if ncolons == 2 {
                slice3 = true;
                if index[1].is_none() {
                    self.error(colons[0], "middle index required in 3-index slice");
                    index[1] = Some(Expr::Bad(BadExpr {
                        from: Pos(colons[0].0 + 1),
                        to: colons[1],
                    }));
                }
                if index[2].is_none() {
                    self.error(colons[1], "final index required in 3-index slice");
                    index[2] = Some(Expr::Bad(BadExpr {
                        from: Pos(colons[1].0 + 1),
                        to: rbrack,
                    }));
                }
            }
            let [low, high, max] = index;
            return Expr::Slice(SliceExpr {
                x: Box::new(x),
                lbrack,
                low: low.map(Box::new),
                high: high.map(Box::new),
                max: max.map(Box::new),
                slice3,
                rbrack,
            });
        }

        if args.is_empty() {
            let idx = index[0].take().unwrap();
            return Expr::Index(IndexExpr {
                x: Box::new(x),
                lbrack,
                index: Box::new(idx),
                rbrack,
            });
        }

        pack_index_expr(x, lbrack, args, rbrack)
    }

    fn parse_call_or_conversion(&mut self, fun: Expr) -> Expr {
        let lparen = self.expect(Tk::Lparen);
        self.expr_lev += 1;
        let mut list: Vec<Expr> = Vec::new();
        let mut ellipsis = NO_POS;
        while self.tok != Tk::Rparen && self.tok != Tk::Eof && !ellipsis.is_valid() {
            list.push(self.parse_rhs());
            if self.tok == Tk::Ellipsis {
                ellipsis = self.pos;
                self.next();
            }
            if !self.at_comma("argument list", Tk::Rparen) {
                break;
            }
            self.next();
        }
        self.expr_lev -= 1;
        let rparen = self.expect_closing(Tk::Rparen, "argument list");
        Expr::Call(CallExpr {
            fun: Box::new(fun),
            lparen,
            args: list,
            ellipsis,
            rparen,
        })
    }

    fn parse_value(&mut self) -> Expr {
        if self.tok == Tk::Lbrace {
            return self.parse_literal_value(None);
        }
        self.parse_expr()
    }

    fn parse_element(&mut self) -> Expr {
        let mut x = self.parse_value();
        if self.tok == Tk::Colon {
            let colon = self.pos;
            self.next();
            let v = self.parse_value();
            x = Expr::KeyValue(KeyValueExpr {
                key: Box::new(x),
                colon,
                value: Box::new(v),
            });
        }
        x
    }

    fn parse_element_list(&mut self) -> Vec<Expr> {
        let mut list = Vec::new();
        while self.tok != Tk::Rbrace && self.tok != Tk::Eof {
            list.push(self.parse_element());
            if !self.at_comma("composite literal", Tk::Rbrace) {
                break;
            }
            self.next();
        }
        list
    }

    fn parse_literal_value(&mut self, typ: Option<Expr>) -> Expr {
        self.inc_nest_lev();
        let r = self.parse_literal_value_inner(typ);
        self.dec_nest_lev();
        r
    }

    fn parse_literal_value_inner(&mut self, typ: Option<Expr>) -> Expr {
        let lbrace = self.expect(Tk::Lbrace);
        let mut elts: Vec<Expr> = Vec::new();
        self.expr_lev += 1;
        if self.tok != Tk::Rbrace {
            elts = self.parse_element_list();
        }
        self.expr_lev -= 1;
        let rbrace = self.expect_closing(Tk::Rbrace, "composite literal");
        Expr::CompositeLit(CompositeLit {
            typ: typ.map(Box::new),
            lbrace,
            elts,
            rbrace,
            incomplete: false,
        })
    }

    fn parse_primary_expr(&mut self, x: Option<Expr>) -> Expr {
        let mut x = match x {
            Some(x) => x,
            None => self.parse_operand(),
        };
        let mut n = 0i32;
        loop {
            n += 1;
            self.nest_lev += 1;
            if self.nest_lev > MAX_NEST_LEV {
                self.error(self.pos, "exceeded max nesting depth");
                self.bailout = true;
                self.tok = Tk::Eof;
                self.nest_lev -= n;
                return x;
            }
            match self.tok {
                Tk::Period => {
                    self.next();
                    match self.tok {
                        Tk::Ident => {
                            x = self.parse_selector(x);
                        }
                        Tk::Lparen => {
                            x = self.parse_type_assertion(x);
                        }
                        _ => {
                            let pos = self.pos;
                            self.error_expected(pos, "selector or type assertion");
                            if self.tok != Tk::Rbrace {
                                self.next();
                            }
                            let sel = Ident {
                                name_pos: pos,
                                name: "_".to_string(),
                            };
                            x = Expr::Selector(SelectorExpr {
                                x: Box::new(x),
                                sel,
                            });
                        }
                    }
                }
                Tk::Lbrack => {
                    x = self.parse_index_or_slice_or_instance(x);
                }
                Tk::Lparen => {
                    x = self.parse_call_or_conversion(x);
                }
                Tk::Lbrace => {
                    enum Dec {
                        Return,
                        Cont,
                    }
                    let dec = {
                        let t = unparen(&x);
                        match t {
                            Expr::Bad(_)
                            | Expr::Ident(_)
                            | Expr::Selector(_)
                            | Expr::Index(_)
                            | Expr::IndexList(_) => {
                                if self.expr_lev < 0 {
                                    Dec::Return
                                } else {
                                    Dec::Cont
                                }
                            }
                            Expr::Array(_) | Expr::Struct(_) | Expr::Map(_) => Dec::Cont,
                            _ => Dec::Return,
                        }
                    };
                    match dec {
                        Dec::Return => {
                            self.nest_lev -= n;
                            return x;
                        }
                        Dec::Cont => {
                            if matches!(&x, Expr::Paren(_)) {
                                let tpos = unparen(&x).pos();
                                self.error(tpos, "cannot parenthesize type in composite literal");
                            }
                            x = self.parse_literal_value(Some(x));
                        }
                    }
                }
                _ => {
                    self.nest_lev -= n;
                    return x;
                }
            }
        }
    }

    fn parse_unary_expr(&mut self) -> Expr {
        self.inc_nest_lev();
        let r = self.parse_unary_expr_inner();
        self.dec_nest_lev();
        r
    }

    fn parse_unary_expr_inner(&mut self) -> Expr {
        match self.tok {
            Tk::Add | Tk::Sub | Tk::Not | Tk::Xor | Tk::And | Tk::Tilde => {
                let pos = self.pos;
                let op = self.tok;
                self.next();
                let x = self.parse_unary_expr();
                Expr::Unary(UnaryExpr {
                    op_pos: pos,
                    op,
                    x: Box::new(x),
                })
            }
            Tk::Arrow => {
                let arrow = self.pos;
                self.next();
                let mut x = self.parse_unary_expr();
                if matches!(x, Expr::Chan(_)) {
                    let (final_arrow, dir) = self.reassoc_chan(&mut x, arrow);
                    if dir == CHAN_SEND {
                        self.error_expected(final_arrow, "channel type");
                    }
                    x
                } else {
                    Expr::Unary(UnaryExpr {
                        op_pos: arrow,
                        op: Tk::Arrow,
                        x: Box::new(x),
                    })
                }
            }
            Tk::Mul => {
                let pos = self.pos;
                self.next();
                let x = self.parse_unary_expr();
                Expr::Star(StarExpr {
                    star: pos,
                    x: Box::new(x),
                })
            }
            _ => self.parse_primary_expr(None),
        }
    }

    /// Re-associate a parsed `<-` with a channel type, mirroring the loop in
    /// go/parser's parseUnaryExpr. Returns the trailing arrow position and the
    /// loop-exit direction.
    fn reassoc_chan(&mut self, cur: &mut Expr, mut arrow: Pos) -> (Pos, i32) {
        if let Expr::Chan(ct) = cur {
            if ct.dir == CHAN_RECV {
                self.error_expected(ct.arrow, "'chan'");
            }
            let t_arrow = ct.arrow;
            ct.begin = arrow;
            ct.arrow = arrow;
            arrow = t_arrow;
            let t_dir = ct.dir;
            ct.dir = CHAN_RECV;
            let dir = t_dir;
            if dir == CHAN_SEND {
                let value: &mut Expr = &mut ct.value;
                self.reassoc_chan(value, arrow)
            } else {
                (arrow, dir)
            }
        } else {
            (arrow, CHAN_SEND)
        }
    }

    fn tok_prec(&self) -> (Tk, i32) {
        let mut tok = self.tok;
        if self.in_rhs && tok == Tk::Assign {
            tok = Tk::Eql;
        }
        (tok, tok.precedence())
    }

    fn parse_binary_expr(&mut self, x: Option<Expr>, prec1: i32) -> Expr {
        let mut x = match x {
            Some(x) => x,
            None => self.parse_unary_expr(),
        };
        let mut n = 0i32;
        loop {
            n += 1;
            self.nest_lev += 1;
            if self.nest_lev > MAX_NEST_LEV {
                self.error(self.pos, "exceeded max nesting depth");
                self.bailout = true;
                self.tok = Tk::Eof;
                self.nest_lev -= n;
                return x;
            }
            let (op, oprec) = self.tok_prec();
            if oprec < prec1 {
                self.nest_lev -= n;
                return x;
            }
            let pos = self.expect(op);
            let y = self.parse_binary_expr(None, oprec + 1);
            x = Expr::Binary(BinaryExpr {
                x: Box::new(x),
                op_pos: pos,
                op,
                y: Box::new(y),
            });
        }
    }

    fn parse_expr(&mut self) -> Expr {
        self.parse_binary_expr(None, crate::token::LOWEST_PREC + 1)
    }

    fn parse_rhs(&mut self) -> Expr {
        let old = self.in_rhs;
        self.in_rhs = true;
        let x = self.parse_expr();
        self.in_rhs = old;
        x
    }

    // ------------------------------------------------------------------
    // Statements.

    fn parse_simple_stmt(&mut self, mode: i32) -> (Stmt, bool) {
        let x = self.parse_list(false);

        if matches!(
            self.tok,
            Tk::Define
                | Tk::Assign
                | Tk::AddAssign
                | Tk::SubAssign
                | Tk::MulAssign
                | Tk::QuoAssign
                | Tk::RemAssign
                | Tk::AndAssign
                | Tk::OrAssign
                | Tk::XorAssign
                | Tk::ShlAssign
                | Tk::ShrAssign
                | Tk::AndNotAssign
        ) {
            let pos = self.pos;
            let tok = self.tok;
            self.next();
            let y: Vec<Expr>;
            let mut is_range = false;
            if mode == RANGE_OK && self.tok == Tk::Range && (tok == Tk::Define || tok == Tk::Assign)
            {
                let rpos = self.pos;
                self.next();
                let rx = self.parse_rhs();
                y = vec![Expr::Unary(UnaryExpr {
                    op_pos: rpos,
                    op: Tk::Range,
                    x: Box::new(rx),
                })];
                is_range = true;
            } else {
                y = self.parse_list(true);
            }
            return (
                Stmt::Assign(AssignStmt {
                    lhs: x,
                    tok_pos: pos,
                    tok,
                    rhs: y,
                }),
                is_range,
            );
        }

        if x.len() > 1 {
            self.error_expected(x[0].pos(), "1 expression");
        }

        match self.tok {
            Tk::Colon => {
                let colon = self.pos;
                self.next();
                let is_ident0 = matches!(&x[0], Expr::Ident(_));
                if mode == LABEL_OK && is_ident0 {
                    let label = match x.into_iter().next().unwrap() {
                        Expr::Ident(id) => id,
                        _ => unreachable!(),
                    };
                    let stmt = self.parse_stmt();
                    return (
                        Stmt::Labeled(Box::new(LabeledStmt { label, colon, stmt })),
                        false,
                    );
                }
                self.error(colon, "illegal label declaration");
                let from = x[0].pos();
                (
                    Stmt::Bad(BadStmt {
                        from,
                        to: Pos(colon.0 + 1),
                    }),
                    false,
                )
            }
            Tk::Arrow => {
                let arrow = self.pos;
                self.next();
                let y = self.parse_rhs();
                let chan = x.into_iter().next().unwrap();
                (
                    Stmt::Send(SendStmt {
                        chan: Box::new(chan),
                        arrow,
                        value: Box::new(y),
                    }),
                    false,
                )
            }
            Tk::Inc | Tk::Dec => {
                let tok = self.tok;
                let tok_pos = self.pos;
                let xx = x.into_iter().next().unwrap();
                let s = Stmt::IncDec(IncDecStmt {
                    x: Box::new(xx),
                    tok_pos,
                    tok,
                });
                self.next();
                (s, false)
            }
            _ => {
                let xx = x.into_iter().next().unwrap();
                (Stmt::Expr(ExprStmt { x: Box::new(xx) }), false)
            }
        }
    }

    fn parse_call_expr(&mut self, call_type: &str) -> Option<CallExpr> {
        let mut x = self.parse_rhs();
        if matches!(&x, Expr::Paren(_)) {
            let xpos = x.pos();
            self.error(
                xpos,
                format!("expression in {call_type} must not be parenthesized"),
            );
            x = unparen_owned(x);
        }
        match x {
            Expr::Call(c) => Some(c),
            Expr::Bad(_) => None,
            other => {
                let endp = self.safe_pos(other.end());
                self.error(
                    endp,
                    format!("expression in {call_type} must be function call"),
                );
                None
            }
        }
    }

    fn parse_go_stmt(&mut self) -> Stmt {
        let pos = self.expect(Tk::Go);
        let call = self.parse_call_expr("go");
        self.expect_semi();
        match call {
            Some(c) => Stmt::Go(GoStmt { go: pos, call: c }),
            None => Stmt::Bad(BadStmt {
                from: pos,
                to: Pos(pos.0 + 2),
            }),
        }
    }

    fn parse_defer_stmt(&mut self) -> Stmt {
        let pos = self.expect(Tk::Defer);
        let call = self.parse_call_expr("defer");
        self.expect_semi();
        match call {
            Some(c) => Stmt::Defer(DeferStmt {
                defer: pos,
                call: c,
            }),
            None => Stmt::Bad(BadStmt {
                from: pos,
                to: Pos(pos.0 + 5),
            }),
        }
    }

    fn parse_return_stmt(&mut self) -> Stmt {
        let pos = self.pos;
        self.expect(Tk::Return);
        let mut x: Vec<Expr> = Vec::new();
        if self.tok != Tk::Semicolon && self.tok != Tk::Rbrace {
            x = self.parse_list(true);
        }
        self.expect_semi();
        Stmt::Return(ReturnStmt {
            return_pos: pos,
            results: x,
        })
    }

    fn parse_branch_stmt(&mut self, tok: Tk) -> Stmt {
        let pos = self.expect(tok);
        let mut label = None;
        if tok == Tk::Goto || ((tok == Tk::Continue || tok == Tk::Break) && self.tok == Tk::Ident) {
            label = Some(self.parse_ident());
        }
        self.expect_semi();
        Stmt::Branch(BranchStmt {
            tok_pos: pos,
            tok,
            label,
        })
    }

    fn make_expr(&mut self, s: Option<Stmt>, want: &str) -> Option<Expr> {
        let s = s?;
        match s {
            Stmt::Expr(es) => Some(*es.x),
            other => {
                let found = if matches!(&other, Stmt::Assign(_)) {
                    "assignment"
                } else {
                    "simple statement"
                };
                let sp = other.pos();
                let se = other.end();
                self.error(
                    sp,
                    format!(
                        "expected {want}, found {found} (missing parentheses around composite literal?)"
                    ),
                );
                Some(Expr::Bad(BadExpr {
                    from: sp,
                    to: self.safe_pos(se),
                }))
            }
        }
    }

    fn parse_if_header(&mut self) -> (Option<Stmt>, Expr) {
        if self.tok == Tk::Lbrace {
            self.error(self.pos, "missing condition in if statement");
            return (
                None,
                Expr::Bad(BadExpr {
                    from: self.pos,
                    to: self.pos,
                }),
            );
        }

        let prev_lev = self.expr_lev;
        self.expr_lev = -1;

        let mut init: Option<Stmt> = None;
        if self.tok != Tk::Semicolon {
            if self.tok == Tk::Var {
                self.next();
                self.error(self.pos, "var declaration not allowed in if initializer");
            }
            let (s, _) = self.parse_simple_stmt(BASIC);
            init = Some(s);
        }

        let mut cond_stmt: Option<Stmt> = None;
        let mut semi_pos = NO_POS;
        let mut semi_lit = String::new();
        if self.tok != Tk::Lbrace {
            if self.tok == Tk::Semicolon {
                semi_pos = self.pos;
                semi_lit = self.lit.as_ref().to_owned();
                self.next();
            } else {
                self.expect(Tk::Semicolon);
            }
            if self.tok != Tk::Lbrace {
                let (s, _) = self.parse_simple_stmt(BASIC);
                cond_stmt = Some(s);
            }
        } else {
            cond_stmt = init.take();
            init = None;
        }

        let mut cond: Option<Expr> = None;
        if cond_stmt.is_some() {
            cond = self.make_expr(cond_stmt, "boolean expression");
        } else if semi_pos.is_valid() {
            if semi_lit == "\n" {
                self.error(semi_pos, "unexpected newline, expecting { after if clause");
            } else {
                self.error(semi_pos, "missing condition in if statement");
            }
        }

        let cond = cond.unwrap_or({
            Expr::Bad(BadExpr {
                from: self.pos,
                to: self.pos,
            })
        });
        self.expr_lev = prev_lev;
        (init, cond)
    }

    fn parse_if_stmt(&mut self) -> Stmt {
        self.inc_nest_lev();
        let r = self.parse_if_stmt_inner();
        self.dec_nest_lev();
        r
    }

    fn parse_if_stmt_inner(&mut self) -> Stmt {
        let pos = self.expect(Tk::If);
        let (init, cond) = self.parse_if_header();
        let body = self.parse_block_stmt();
        let mut els: Option<Stmt> = None;
        if self.tok == Tk::Else {
            self.next();
            match self.tok {
                Tk::If => {
                    els = Some(self.parse_if_stmt());
                }
                Tk::Lbrace => {
                    let b = self.parse_block_stmt();
                    self.expect_semi();
                    els = Some(Stmt::Block(b));
                }
                _ => {
                    self.error_expected(self.pos, "if statement or block");
                    els = Some(Stmt::Bad(BadStmt {
                        from: self.pos,
                        to: self.pos,
                    }));
                }
            }
        } else {
            self.expect_semi();
        }
        Stmt::If(Box::new(IfStmt {
            if_pos: pos,
            init,
            cond: Box::new(cond),
            body,
            els,
        }))
    }

    fn parse_case_clause(&mut self) -> Stmt {
        let pos = self.pos;
        let mut list: Vec<Expr> = Vec::new();
        if self.tok == Tk::Case {
            self.next();
            list = self.parse_list(true);
        } else {
            self.expect(Tk::Default);
        }
        let colon = self.expect(Tk::Colon);
        let body = self.parse_stmt_list();
        Stmt::CaseClause(CaseClause {
            case: pos,
            list,
            colon,
            body,
        })
    }

    fn is_type_switch_assert(x: &Expr) -> bool {
        matches!(x, Expr::TypeAssert(a) if a.typ.is_none())
    }

    fn is_type_switch_guard(&mut self, s: Option<&Stmt>) -> bool {
        match s {
            Some(Stmt::Expr(es)) => Self::is_type_switch_assert(&es.x),
            Some(Stmt::Assign(a))
                if a.lhs.len() == 1
                    && a.rhs.len() == 1
                    && Self::is_type_switch_assert(&a.rhs[0]) =>
            {
                match a.tok {
                    Tk::Assign => {
                        let tok_pos = a.tok_pos;
                        self.error(tok_pos, "expected ':=', found '='");
                        true
                    }
                    Tk::Define => true,
                    _ => false,
                }
            }
            _ => false,
        }
    }

    fn parse_switch_stmt(&mut self) -> Stmt {
        let pos = self.expect(Tk::Switch);

        let mut s1: Option<Stmt> = None;
        let mut s2: Option<Stmt> = None;
        if self.tok != Tk::Lbrace {
            let prev = self.expr_lev;
            self.expr_lev = -1;
            if self.tok != Tk::Semicolon {
                let (s, _) = self.parse_simple_stmt(BASIC);
                s2 = Some(s);
            }
            if self.tok == Tk::Semicolon {
                self.next();
                s1 = s2.take();
                s2 = None;
                if self.tok != Tk::Lbrace {
                    let (s, _) = self.parse_simple_stmt(BASIC);
                    s2 = Some(s);
                }
            }
            self.expr_lev = prev;
        }

        let type_switch = self.is_type_switch_guard(s2.as_ref());
        let lbrace = self.expect(Tk::Lbrace);
        let mut list: Vec<Stmt> = Vec::new();
        while self.tok == Tk::Case || self.tok == Tk::Default {
            list.push(self.parse_case_clause());
        }
        let rbrace = self.expect(Tk::Rbrace);
        self.expect_semi();
        let body = BlockStmt {
            lbrace,
            list,
            rbrace,
        };

        if type_switch {
            Stmt::TypeSwitch(Box::new(TypeSwitchStmt {
                switch: pos,
                init: s1,
                assign: s2.unwrap(),
                body,
            }))
        } else {
            let tag = self.make_expr(s2, "switch expression");
            Stmt::Switch(Box::new(SwitchStmt {
                switch: pos,
                init: s1,
                tag: tag.map(Box::new),
                body,
            }))
        }
    }

    fn parse_comm_clause(&mut self) -> Stmt {
        let pos = self.pos;
        let mut comm: Option<Stmt> = None;
        if self.tok == Tk::Case {
            self.next();
            let lhs = self.parse_list(false);
            if self.tok == Tk::Arrow {
                if lhs.len() > 1 {
                    self.error_expected(lhs[0].pos(), "1 expression");
                }
                let arrow = self.pos;
                self.next();
                let rhs = self.parse_rhs();
                let chan = lhs.into_iter().next().unwrap();
                comm = Some(Stmt::Send(SendStmt {
                    chan: Box::new(chan),
                    arrow,
                    value: Box::new(rhs),
                }));
            } else {
                let tok = self.tok;
                if tok == Tk::Assign || tok == Tk::Define {
                    let mut lhs = lhs;
                    if lhs.len() > 2 {
                        self.error_expected(lhs[0].pos(), "1 or 2 expressions");
                        lhs.truncate(2);
                    }
                    let pos2 = self.pos;
                    self.next();
                    let rhs = self.parse_rhs();
                    comm = Some(Stmt::Assign(AssignStmt {
                        lhs,
                        tok_pos: pos2,
                        tok,
                        rhs: vec![rhs],
                    }));
                } else {
                    if lhs.len() > 1 {
                        self.error_expected(lhs[0].pos(), "1 expression");
                    }
                    let xx = lhs.into_iter().next().unwrap();
                    comm = Some(Stmt::Expr(ExprStmt { x: Box::new(xx) }));
                }
            }
        } else {
            self.expect(Tk::Default);
        }

        let colon = self.expect(Tk::Colon);
        let body = self.parse_stmt_list();
        Stmt::CommClause(Box::new(CommClause {
            case: pos,
            comm,
            colon,
            body,
        }))
    }

    fn parse_select_stmt(&mut self) -> Stmt {
        let pos = self.expect(Tk::Select);
        let lbrace = self.expect(Tk::Lbrace);
        let mut list = Vec::new();
        while self.tok == Tk::Case || self.tok == Tk::Default {
            list.push(self.parse_comm_clause());
        }
        let rbrace = self.expect(Tk::Rbrace);
        self.expect_semi();
        Stmt::Select(SelectStmt {
            select: pos,
            body: BlockStmt {
                lbrace,
                list,
                rbrace,
            },
        })
    }

    fn parse_for_stmt(&mut self) -> Stmt {
        let pos = self.expect(Tk::For);

        let mut s1: Option<Stmt> = None;
        let mut s2: Option<Stmt> = None;
        let mut s3: Option<Stmt> = None;
        let mut is_range = false;
        if self.tok != Tk::Lbrace {
            let prev = self.expr_lev;
            self.expr_lev = -1;
            if self.tok != Tk::Semicolon {
                if self.tok == Tk::Range {
                    let rpos = self.pos;
                    self.next();
                    let rx = self.parse_rhs();
                    let y = vec![Expr::Unary(UnaryExpr {
                        op_pos: rpos,
                        op: Tk::Range,
                        x: Box::new(rx),
                    })];
                    s2 = Some(Stmt::Assign(AssignStmt {
                        lhs: Vec::new(),
                        tok_pos: NO_POS,
                        tok: Tk::Illegal,
                        rhs: y,
                    }));
                    is_range = true;
                } else {
                    let (s, r) = self.parse_simple_stmt(RANGE_OK);
                    s2 = Some(s);
                    is_range = r;
                }
            }
            if !is_range && self.tok == Tk::Semicolon {
                self.next();
                s1 = s2.take();
                s2 = None;
                if self.tok != Tk::Semicolon {
                    let (s, _) = self.parse_simple_stmt(BASIC);
                    s2 = Some(s);
                }
                self.expect_semi();
                if self.tok != Tk::Lbrace {
                    let (s, _) = self.parse_simple_stmt(BASIC);
                    s3 = Some(s);
                }
            }
            self.expr_lev = prev;
        }

        let body = self.parse_block_stmt();
        self.expect_semi();

        if is_range {
            let as_ = match s2.unwrap() {
                Stmt::Assign(a) => a,
                _ => unreachable!(),
            };
            let lhs_len = as_.lhs.len();
            let (key, value): (Option<Expr>, Option<Expr>) = match lhs_len {
                0 => (None, None),
                1 => {
                    let mut it = as_.lhs.into_iter();
                    (Some(it.next().unwrap()), None)
                }
                2 => {
                    let mut it = as_.lhs.into_iter();
                    (Some(it.next().unwrap()), Some(it.next().unwrap()))
                }
                _ => {
                    let errp = as_.lhs[lhs_len - 1].pos();
                    self.error_expected(errp, "at most 2 expressions");
                    return Stmt::Bad(BadStmt {
                        from: pos,
                        to: self.safe_pos(body.end()),
                    });
                }
            };
            let range_pos = as_.rhs[0].pos();
            let x = match as_.rhs.into_iter().next().unwrap() {
                Expr::Unary(u) => *u.x,
                _ => unreachable!(),
            };
            return Stmt::Range(Box::new(RangeStmt {
                for_pos: pos,
                key: key.map(Box::new),
                value: value.map(Box::new),
                tok_pos: as_.tok_pos,
                tok: as_.tok,
                range: range_pos,
                x: Box::new(x),
                body,
            }));
        }

        let cond = self.make_expr(s2, "boolean or range expression");
        Stmt::For(Box::new(ForStmt {
            for_pos: pos,
            init: s1,
            cond: cond.map(Box::new),
            post: s3,
            body,
        }))
    }

    fn parse_stmt(&mut self) -> Stmt {
        self.inc_nest_lev();
        let r = self.parse_stmt_inner();
        self.dec_nest_lev();
        r
    }

    fn parse_stmt_inner(&mut self) -> Stmt {
        match self.tok {
            Tk::Const | Tk::Type | Tk::Var => Stmt::Decl(DeclStmt {
                decl: Box::new(self.parse_decl(tok_stmt_start)),
            }),
            Tk::Ident
            | Tk::Int
            | Tk::Float
            | Tk::Imag
            | Tk::Char
            | Tk::String
            | Tk::Func
            | Tk::Lparen
            | Tk::Lbrack
            | Tk::Struct
            | Tk::Map
            | Tk::Chan
            | Tk::Interface
            | Tk::Add
            | Tk::Sub
            | Tk::Mul
            | Tk::And
            | Tk::Xor
            | Tk::Arrow
            | Tk::Not => {
                let (s, _) = self.parse_simple_stmt(LABEL_OK);
                if !matches!(&s, Stmt::Labeled(_)) {
                    self.expect_semi();
                }
                s
            }
            Tk::Go => self.parse_go_stmt(),
            Tk::Defer => self.parse_defer_stmt(),
            Tk::Return => self.parse_return_stmt(),
            Tk::Break | Tk::Continue | Tk::Goto | Tk::Fallthrough => {
                let tok = self.tok;
                self.parse_branch_stmt(tok)
            }
            Tk::Lbrace => {
                let b = self.parse_block_stmt();
                self.expect_semi();
                Stmt::Block(b)
            }
            Tk::If => self.parse_if_stmt(),
            Tk::Switch => self.parse_switch_stmt(),
            Tk::Select => self.parse_select_stmt(),
            Tk::For => self.parse_for_stmt(),
            Tk::Semicolon => {
                let s = Stmt::Empty(EmptyStmt {
                    semicolon: self.pos,
                    implicit: self.lit == "\n",
                });
                self.next();
                s
            }
            Tk::Rbrace => Stmt::Empty(EmptyStmt {
                semicolon: self.pos,
                implicit: true,
            }),
            _ => {
                let pos = self.pos;
                self.error_expected(pos, "statement");
                self.advance(tok_stmt_start);
                Stmt::Bad(BadStmt {
                    from: pos,
                    to: self.pos,
                })
            }
        }
    }

    // ------------------------------------------------------------------
    // Declarations.

    fn parse_spec(&mut self, kind: SpecKind, doc: Option<CommentGroup>, keyword: Tk) -> Spec {
        match kind {
            SpecKind::Import => self.parse_import_spec(doc),
            SpecKind::Value => self.parse_value_spec(doc, keyword),
            SpecKind::Type => self.parse_type_spec(doc),
        }
    }

    fn parse_import_spec(&mut self, doc: Option<CommentGroup>) -> Spec {
        let mut ident: Option<Ident> = None;
        match self.tok {
            Tk::Ident => {
                ident = Some(self.parse_ident());
            }
            Tk::Period => {
                ident = Some(Ident {
                    name_pos: self.pos,
                    name: ".".to_string(),
                });
                self.next();
            }
            _ => {}
        }

        let pos = self.pos;
        let mut path = String::new();
        let mut end = NO_POS;
        if self.tok == Tk::String {
            path = self.lit.as_ref().to_owned();
            end = self.scanner.end();
            self.next();
        } else if self.tok.is_literal() {
            self.error(pos, "import path must be a string");
            self.next();
        } else {
            self.error(pos, "missing import path");
            self.advance(tok_expr_end);
        }
        let comment = self.expect_semi();

        let spec = ImportSpec {
            doc,
            name: ident,
            path: BasicLit {
                value_pos: pos,
                value_end: end,
                kind: Tk::String,
                value: path,
            },
            comment,
            end_pos: NO_POS,
        };
        self.imports.push(spec.clone());
        Spec::Import(spec)
    }

    fn parse_value_spec(&mut self, doc: Option<CommentGroup>, keyword: Tk) -> Spec {
        let idents = self.parse_ident_list();
        let mut typ: Option<Expr> = None;
        let mut values: Vec<Expr> = Vec::new();
        match keyword {
            Tk::Const => {
                if self.tok != Tk::Eof && self.tok != Tk::Semicolon && self.tok != Tk::Rparen {
                    typ = self.try_ident_or_type();
                    if self.tok == Tk::Assign {
                        self.next();
                        values = self.parse_list(true);
                    }
                }
            }
            Tk::Var => {
                if self.tok != Tk::Assign {
                    typ = Some(self.parse_type());
                }
                if self.tok == Tk::Assign {
                    self.next();
                    values = self.parse_list(true);
                }
            }
            _ => unreachable!(),
        }
        let comment = self.expect_semi();
        Spec::Value(ValueSpec {
            doc,
            names: idents,
            typ: typ.map(Box::new),
            values,
            comment,
        })
    }

    fn parse_generic_type(
        &mut self,
        spec: &mut TypeSpec,
        open_pos: Pos,
        name0: Ident,
        typ0: Option<Expr>,
    ) {
        let list = self.parse_parameter_list(Some(name0), typ0, Tk::Rbrack, false);
        let close_pos = self.expect(Tk::Rbrack);
        spec.type_params = Some(FieldList {
            opening: open_pos,
            list,
            closing: close_pos,
        });
        if self.tok == Tk::Assign {
            spec.assign = self.pos;
            self.next();
        }
        spec.typ = Some(Box::new(self.parse_type()));
    }

    fn parse_type_spec(&mut self, doc: Option<CommentGroup>) -> Spec {
        let name = self.parse_ident();
        let mut spec = TypeSpec {
            doc,
            name,
            type_params: None,
            assign: NO_POS,
            typ: None,
            comment: None,
        };

        if self.tok == Tk::Lbrack {
            let lbrack = self.pos;
            self.next();
            if self.tok == Tk::Ident {
                let mut x: Expr = Expr::Ident(self.parse_ident());
                if self.tok != Tk::Lbrack {
                    self.expr_lev += 1;
                    let lhs = self.parse_primary_expr(Some(x));
                    x = self.parse_binary_expr(Some(lhs), crate::token::LOWEST_PREC + 1);
                    self.expr_lev -= 1;
                }
                let force = self.tok == Tk::Comma;
                let x_clone = x.clone();
                let (pname, ptype) = extract_name(x, force);
                match pname {
                    Some(pname) if ptype.is_some() || self.tok != Tk::Rbrack => {
                        self.parse_generic_type(&mut spec, lbrack, pname, ptype);
                    }
                    _ => {
                        spec.typ = Some(Box::new(self.parse_array_type(lbrack, Some(x_clone))));
                    }
                }
            } else {
                spec.typ = Some(Box::new(self.parse_array_type(lbrack, None)));
            }
        } else {
            if self.tok == Tk::Assign {
                spec.assign = self.pos;
                self.next();
            }
            spec.typ = Some(Box::new(self.parse_type()));
        }

        spec.comment = self.expect_semi();
        Spec::Type(spec)
    }

    fn parse_gen_decl(&mut self, keyword: Tk, kind: SpecKind) -> Decl {
        let doc = self.lead_comment.clone();
        let pos = self.expect(keyword);
        let mut lparen = NO_POS;
        let mut rparen = NO_POS;
        let mut list: Vec<Spec> = Vec::new();
        if self.tok == Tk::Lparen {
            lparen = self.pos;
            self.next();
            while self.tok != Tk::Rparen && self.tok != Tk::Eof {
                let d = self.lead_comment.clone();
                list.push(self.parse_spec(kind, d, keyword));
            }
            rparen = self.expect(Tk::Rparen);
            self.expect_semi();
        } else {
            list.push(self.parse_spec(kind, None, keyword));
        }
        Decl::Gen(GenDecl {
            doc,
            tok_pos: pos,
            tok: keyword,
            lparen,
            specs: list,
            rparen,
        })
    }

    fn parse_func_decl(&mut self) -> Decl {
        let doc = self.lead_comment.clone();
        let pos = self.expect(Tk::Func);

        let mut recv: Option<FieldList> = None;
        if self.tok == Tk::Lparen {
            recv = self.parse_parameters(false);
        }

        let ident = self.parse_ident();

        let mut tparams: Option<FieldList> = None;
        if self.tok == Tk::Lbrack {
            tparams = self.parse_type_parameters();
            if recv.is_some() && tparams.is_some() {
                let opening = tparams.as_ref().unwrap().opening;
                self.error(opening, "method must have no type parameters");
                tparams = None;
            }
        }
        let params = self.parse_parameters(false);
        let results = self.parse_parameters(true);

        let mut body: Option<BlockStmt> = None;
        match self.tok {
            Tk::Lbrace => {
                body = Some(self.parse_body());
                self.expect_semi();
            }
            Tk::Semicolon => {
                self.next();
                if self.tok == Tk::Lbrace {
                    self.error(self.pos, "unexpected semicolon or newline before {");
                    body = Some(self.parse_body());
                    self.expect_semi();
                }
            }
            _ => {
                self.expect_semi();
            }
        }

        Decl::Func(FuncDecl {
            doc,
            recv,
            name: ident,
            typ: FuncType {
                func: pos,
                type_params: tparams,
                params,
                results,
            },
            body,
        })
    }

    fn parse_decl(&mut self, sync: fn(Tk) -> bool) -> Decl {
        match self.tok {
            Tk::Import => self.parse_gen_decl(Tk::Import, SpecKind::Import),
            Tk::Const => self.parse_gen_decl(Tk::Const, SpecKind::Value),
            Tk::Var => self.parse_gen_decl(Tk::Var, SpecKind::Value),
            Tk::Type => self.parse_gen_decl(Tk::Type, SpecKind::Type),
            Tk::Func => self.parse_func_decl(),
            _ => {
                let pos = self.pos;
                self.error_expected(pos, "declaration");
                self.advance(sync);
                Decl::Bad(BadDecl {
                    from: pos,
                    to: self.pos,
                })
            }
        }
    }

    // ------------------------------------------------------------------
    // Source files.

    fn parse_file(&mut self) -> Option<GoFile> {
        if !self.errors.is_empty() {
            return None;
        }

        let doc = self.lead_comment.clone();
        let pos = self.expect(Tk::Package);
        let ident = self.parse_ident();
        if ident.name == "_" && self.mode.contains(Mode::DECLARATION_ERRORS) {
            self.error(self.pos, "invalid package name _");
        }
        self.expect_semi();

        if !self.errors.is_empty() {
            return None;
        }

        let mut decls: Vec<Decl> = Vec::new();
        if !self.mode.contains(Mode::PACKAGE_CLAUSE_ONLY) {
            while self.tok == Tk::Import {
                decls.push(self.parse_gen_decl(Tk::Import, SpecKind::Import));
            }

            if !self.mode.contains(Mode::IMPORTS_ONLY) {
                let mut prev = Tk::Import;
                while self.tok != Tk::Eof {
                    if self.tok == Tk::Import && prev != Tk::Import {
                        self.error(self.pos, "imports must appear before other declarations");
                    }
                    prev = self.tok;
                    decls.push(self.parse_decl(tok_decl_start));
                }
            }
        }

        Some(GoFile {
            doc,
            package: pos,
            name: ident,
            decls,
            file_start: NO_POS,
            file_end: NO_POS,
            imports: std::mem::take(&mut self.imports),
            go_version: self.go_version.clone(),
            comments: std::mem::take(&mut self.comments),
        })
    }
}

fn sort_errors(errors: &mut [ParseError]) {
    errors.sort_by(|a, b| {
        a.position
            .filename
            .cmp(&b.position.filename)
            .then(a.position.line.cmp(&b.position.line))
            .then(a.position.column.cmp(&b.position.column))
            .then(a.message.cmp(&b.message))
    });
}

/// Parse a complete Go source file into the typed [`GoFile`] AST (an empty
/// `File` node when the source is not a valid Go file), together with the sorted
/// diagnostics. Callers that want the JSON shape `go/parser` produces serialize
/// it with [`GoFile::to_value`].
pub fn parse_file(file: File, src: &[u8], mode: Mode) -> (Option<GoFile>, Vec<ParseError>) {
    let base = file.base();
    let size = file.size();
    let mut p = Parser::new(file, src, mode);
    let parsed = p.parse_file();

    let gofile = parsed.unwrap_or_else(|| GoFile {
        doc: None,
        package: NO_POS,
        name: Ident {
            name_pos: NO_POS,
            name: String::new(),
        },
        decls: Vec::new(),
        file_start: NO_POS,
        file_end: NO_POS,
        imports: Vec::new(),
        go_version: String::new(),
        comments: Vec::new(),
    });
    let mut gofile = gofile;
    gofile.file_start = Pos(base);
    gofile.file_end = Pos(base + size);

    let mut errors = p.into_errors();
    sort_errors(&mut errors);
    (Some(gofile), errors)
}

/// Parse a single Go expression, mirroring `parser.ParseExprFrom`.
pub fn parse_expr(
    fset: &FileSet,
    file: File,
    src: &[u8],
    mode: Mode,
) -> (Option<Value>, Vec<ParseError>) {
    let mut p = Parser::new(file, src, mode);
    let expr = p.parse_rhs();
    if p.tok == Tk::Semicolon && p.lit == "\n" {
        p.next();
    }
    p.expect(Tk::Eof);
    let ast = expr.to_value(fset);
    let mut errors = p.into_errors();
    sort_errors(&mut errors);
    (Some(ast), errors)
}
