//! The Go parser, building a flat [`Ast`].
//!
//! A port of [`crate::goparser`] (itself a port of `go/parser`): the same
//! productions, error messages and recovery, with nodes written to the
//! tree's arenas instead of boxed. Lists are built on per-type scratch
//! stacks: a production pushes its items, then moves the run it pushed into
//! the tree as one [`List`]. Nested productions push and take their own runs
//! above it, so the stacks never interleave.

use std::borrow::Cow;
use std::sync::Arc;

use super::*;
use crate::parser::{Mode, ParseError};
use crate::scanner::{Mode as ScanMode, Scanner};
use crate::token::{File as TokenFile, FileSet, NO_POS, Pos, Token as Tk};

const MAX_NEST_LEV: i32 = 100_000;

// parseSimpleStmt modes.
const BASIC: i32 = 0;
const LABEL_OK: i32 = 1;
const RANGE_OK: i32 = 2;

#[derive(Clone, Copy)]
enum SpecKind {
    Import,
    Value,
    Type,
}

/// A parameter under construction, mirroring go/parser's internal `field`.
#[derive(Clone, Copy)]
struct ParamField {
    name: Option<Ident>,
    typ: Option<ExprId>,
}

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

/// Parses a Go source file into a flat [`Ast`] (an empty file node when the
/// source is not a valid Go file), with the sorted diagnostics: what
/// [`crate::parser::parse_file_output`] gives, as a flat tree.
///
/// The source is a `str`: Go source is UTF-8, and the tree's text points
/// into it.
pub fn parse_file(
    fset: &FileSet,
    filename: &str,
    source: impl Into<Arc<str>>,
    mode: Mode,
) -> (Ast, Vec<ParseError>) {
    let source: Arc<str> = source.into();
    let file = fset.add_file(filename, -1, source.len() as i32);
    file.set_lines_for_content(source.as_bytes());
    let mode = mode | Mode::SKIP_OBJECT_RESOLUTION;

    let base = file.base();
    let size = file.size();
    let mut p = Parser::new(file, &source, Ast::new(source.clone()), mode);
    p.parse_file();
    let mut errors = std::mem::take(&mut p.errors);
    let mut ast = p.ast;
    ast.shrink();
    ast.file.file_start = Pos(base);
    ast.file.file_end = Pos(base + size);
    sort_errors(&mut errors);
    (ast, errors)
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

struct Parser<'a> {
    ast: Ast,
    src: &'a str,
    file: TokenFile,
    base: i32,
    scanner: Scanner<'a>,
    scan_err_seen: usize,
    errors: Vec<ParseError>,
    mode: Mode,

    // Comments.
    lead_comment: Option<CommentGroupId>,
    line_comment: Option<CommentGroupId>,
    top: bool,

    // Look-ahead token.
    pos: Pos,
    tok: Tk,
    lit: Cow<'a, str>,

    // Error recovery.
    sync_pos: Pos,
    sync_cnt: i32,

    // Non-syntactic control.
    expr_lev: i32,
    in_rhs: bool,

    imports: Vec<SpecId>,
    nest_lev: i32,
    bailout: bool,

    /// The `_` of a missing name, shared.
    underscore: Text,

    // Scratch stacks for lists under construction.
    expr_stack: Vec<ExprId>,
    stmt_stack: Vec<StmtId>,
    ident_stack: Vec<Ident>,
    field_stack: Vec<FieldId>,
    spec_stack: Vec<SpecId>,
    decl_stack: Vec<DeclId>,
}

impl<'a> Parser<'a> {
    fn new(file: TokenFile, src: &'a str, mut ast: Ast, mode: Mode) -> Self {
        let scanner = Scanner::new(file.clone(), src.as_bytes(), ScanMode::SCAN_COMMENTS);
        let underscore = ast.owned_text("_");
        let base = file.base();
        let mut p = Parser {
            ast,
            src,
            file,
            base,
            scanner,
            scan_err_seen: 0,
            errors: Vec::new(),
            mode,
            lead_comment: None,
            line_comment: None,
            top: true,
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
            underscore,
            expr_stack: Vec::new(),
            stmt_stack: Vec::new(),
            ident_stack: Vec::new(),
            field_stack: Vec::new(),
            spec_stack: Vec::new(),
            decl_stack: Vec::new(),
        };
        p.next();
        p
    }

    // ------------------------------------------------------------------
    // Building.

    fn expr(&self, id: ExprId) -> Expr {
        *self.ast.expr(id)
    }

    fn push(&mut self, e: Expr) -> ExprId {
        self.ast.push_expr(e)
    }

    fn bad(&mut self, from: Pos, to: Pos) -> ExprId {
        self.push(Expr::Bad(BadExpr { from, to }))
    }

    fn ident_expr(&mut self, id: Ident) -> ExprId {
        self.push(Expr::Ident(id))
    }

    fn stmt(&mut self, s: Stmt) -> StmtId {
        self.ast.push_stmt(s)
    }

    /// The current token's text, from the source when it is a slice of it.
    fn lit_text(&mut self) -> Text {
        if let Cow::Borrowed(s) = &self.lit {
            let start = s.as_ptr() as usize;
            let base = self.src.as_ptr() as usize;
            if start >= base && start + s.len() <= base + self.src.len() {
                return self.ast.source_text(start - base, s.len());
            }
        }
        let owned = self.lit.to_string();
        self.ast.owned_text(&owned)
    }

    fn take_exprs(&mut self, mark: usize) -> List<ExprId> {
        self.ast.push_list(self.expr_stack.drain(mark..))
    }

    fn take_stmts(&mut self, mark: usize) -> List<StmtId> {
        self.ast.push_list(self.stmt_stack.drain(mark..))
    }

    fn take_idents(&mut self, mark: usize) -> List<Ident> {
        self.ast.push_list(self.ident_stack.drain(mark..))
    }

    fn take_fields(&mut self, mark: usize) -> List<FieldId> {
        self.ast.push_list(self.field_stack.drain(mark..))
    }

    fn take_specs(&mut self, mark: usize) -> List<SpecId> {
        self.ast.push_list(self.spec_stack.drain(mark..))
    }

    fn pos_of(&self, e: ExprId) -> Pos {
        self.ast.expr_pos(e)
    }

    fn end_of(&self, e: ExprId) -> Pos {
        self.ast.expr_end(e)
    }

    fn unparen(&self, mut e: ExprId) -> ExprId {
        while let Expr::Paren(ParenExpr { x, .. }) = self.expr(e) {
            e = x;
        }
        e
    }

    /// `isTypeElem`: whether x is a (possibly parenthesized) type element.
    fn is_type_elem(&self, x: ExprId) -> bool {
        match self.expr(x) {
            Expr::Array(ArrayType { .. })
            | Expr::Struct(StructType { .. })
            | Expr::Func(_)
            | Expr::Interface(InterfaceType { .. })
            | Expr::Map(MapType { .. })
            | Expr::Chan(ChanType { .. }) => true,
            Expr::Binary(BinaryExpr { x, y, .. }) => self.is_type_elem(x) || self.is_type_elem(y),
            Expr::Unary(UnaryExpr { op, .. }) => op == Tk::Tilde,
            Expr::Paren(ParenExpr { x, .. }) => self.is_type_elem(x),
            _ => false,
        }
    }

    /// `extractName`. When there is no name, the second value is `x` itself:
    /// every path that finds none leaves the expression as it was.
    fn extract_name(&mut self, x: ExprId, force: bool) -> (Option<Ident>, Option<ExprId>) {
        match self.expr(x) {
            Expr::Ident(id) => (Some(id), None),
            Expr::Binary(BinaryExpr {
                x: bx,
                op_pos,
                op,
                y,
            }) => match op {
                Tk::Mul => match self.expr(bx) {
                    Expr::Ident(name) if force || self.is_type_elem(y) => {
                        let star = self.push(Expr::Star(StarExpr { star: op_pos, x: y }));
                        (Some(name), Some(star))
                    }
                    _ => (None, Some(x)),
                },
                Tk::Or => {
                    let force2 = force || self.is_type_elem(y);
                    match self.extract_name(bx, force2) {
                        (Some(name), Some(lhs)) => {
                            let nb = self.push(Expr::Binary(BinaryExpr {
                                x: lhs,
                                op_pos,
                                op,
                                y,
                            }));
                            (Some(name), Some(nb))
                        }
                        _ => (None, Some(x)),
                    }
                }
                _ => (None, Some(x)),
            },
            Expr::Call(c) => {
                let args = self.ast.list(c.args);
                match self.expr(c.fun) {
                    Expr::Ident(name)
                        if args.len() == 1
                            && c.ellipsis == NO_POS
                            && (force || self.is_type_elem(args[0])) =>
                    {
                        let arg0 = args[0];
                        let paren = self.push(Expr::Paren(ParenExpr {
                            lparen: c.lparen,
                            x: arg0,
                            rparen: c.rparen,
                        }));
                        (Some(name), Some(paren))
                    }
                    _ => (None, Some(x)),
                }
            }
            _ => (None, Some(x)),
        }
    }

    /// `packIndexExpr` over the expressions pushed since `mark`.
    fn pack_index_expr(&mut self, x: ExprId, lbrack: Pos, mark: usize, rbrack: Pos) -> ExprId {
        match self.expr_stack.len() - mark {
            0 => unreachable!("packIndexExpr with empty expr slice"),
            1 => {
                let index = self.expr_stack.pop().unwrap();
                self.push(Expr::Index(IndexExpr {
                    x,
                    lbrack,
                    index,
                    rbrack,
                }))
            }
            _ => {
                let indices = self.take_exprs(mark);
                self.push(Expr::IndexList(IndexListExpr {
                    x,
                    lbrack,
                    indices,
                    rbrack,
                }))
            }
        }
    }

    // ------------------------------------------------------------------
    // Scanning, comments, and errors.

    fn drain_scanner_errors(&mut self) {
        let errs = self.scanner.errors();
        if self.scan_err_seen >= errs.len() {
            return;
        }
        let new: Vec<crate::scanner::Error> = errs[self.scan_err_seen..].to_vec();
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
                    self.ast.file.go_version = crate::constraint::go_version(&expr);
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

    fn consume_comment(&mut self) -> i32 {
        let mut endline = self.line_for(self.pos);
        if self.lit.as_bytes().get(1) == Some(&b'*') {
            endline += self.lit.bytes().filter(|&b| b == b'\n').count() as i32;
        }
        let text = self.lit_text();
        self.ast.comments.push(Comment {
            slash: self.pos,
            text,
        });
        self.next0();
        endline
    }

    fn consume_comment_group(&mut self, n: i32) -> (CommentGroupId, i32) {
        let start = self.ast.comments.len();
        let mut endline = self.line_for(self.pos);
        while self.tok == Tk::Comment && self.line_for(self.pos) <= endline + n {
            endline = self.consume_comment();
        }
        let list = self.ast.list_from(start);
        (self.ast.push_comment_group(CommentGroup { list }), endline)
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
            let mut comment: Option<CommentGroupId> = None;
            let mut endline: i32;

            if self.line_for(self.pos) == self.line_for(prev) {
                let (c, el) = self.consume_comment_group(0);
                endline = el;
                comment = Some(c);
                if self.line_for(self.pos) != endline
                    || self.tok == Tk::Semicolon
                    || self.tok == Tk::Eof
                {
                    self.line_comment = comment;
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
        let epos = self.file.position(pos);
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

    fn expect_semi(&mut self) -> Option<CommentGroupId> {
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

    fn consume_semi(&mut self) -> Option<CommentGroupId> {
        if self.lit == ";" {
            // Explicit semicolon: use the following comments.
            self.next();
            self.line_comment
        } else {
            // Artificial semicolon: use the preceding comments.
            let comment = self.line_comment;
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
        let size = self.file.size();
        if pos.0 < self.base || pos.0 > self.base + size {
            Pos(self.base + size)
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
            let name = self.lit_text();
            self.next();
            name
        } else {
            self.expect(Tk::Ident);
            self.underscore
        };
        Ident {
            name_pos: pos,
            name,
        }
    }

    fn missing_ident(&self, pos: Pos) -> Ident {
        Ident {
            name_pos: pos,
            name: self.underscore,
        }
    }

    fn parse_ident_list(&mut self) -> List<Ident> {
        let mark = self.ident_stack.len();
        let first = self.parse_ident();
        self.ident_stack.push(first);
        while self.tok == Tk::Comma {
            self.next();
            let id = self.parse_ident();
            self.ident_stack.push(id);
        }
        self.take_idents(mark)
    }

    /// `parseExprList`, leaving the expressions on the stack: returns its
    /// mark.
    fn stack_expr_list(&mut self) -> usize {
        let mark = self.expr_stack.len();
        let first = self.parse_expr();
        self.expr_stack.push(first);
        while self.tok == Tk::Comma {
            self.next();
            let e = self.parse_expr();
            self.expr_stack.push(e);
        }
        mark
    }

    /// `parseList`, leaving the expressions on the stack: returns its mark.
    fn stack_list(&mut self, in_rhs: bool) -> usize {
        let old = self.in_rhs;
        self.in_rhs = in_rhs;
        let mark = self.stack_expr_list();
        self.in_rhs = old;
        mark
    }

    fn parse_list(&mut self, in_rhs: bool) -> List<ExprId> {
        let mark = self.stack_list(in_rhs);
        self.take_exprs(mark)
    }

    // ------------------------------------------------------------------
    // Types.

    fn parse_type(&mut self) -> ExprId {
        match self.try_ident_or_type() {
            Some(t) => t,
            None => {
                let pos = self.pos;
                self.error_expected(pos, "type");
                self.advance(tok_expr_end);
                self.bad(pos, self.pos)
            }
        }
    }

    fn parse_qualified_ident(&mut self, ident: Option<Ident>) -> ExprId {
        let typ = self.parse_type_name(ident);
        if self.tok == Tk::Lbrack {
            self.parse_type_instance(typ)
        } else {
            typ
        }
    }

    fn parse_type_name(&mut self, ident: Option<Ident>) -> ExprId {
        let ident = ident.unwrap_or_else(|| self.parse_ident());
        let x = self.ident_expr(ident);
        if self.tok == Tk::Period {
            self.next();
            let sel = self.parse_ident();
            return self.push(Expr::Selector(SelectorExpr { x, sel }));
        }
        x
    }

    fn parse_array_type(&mut self, lbrack: Pos, len: Option<ExprId>) -> ExprId {
        let mut len = len;
        if len.is_none() {
            self.expr_lev += 1;
            if self.tok == Tk::Ellipsis {
                len = Some(self.push(Expr::Ellipsis(Ellipsis {
                    ellipsis: self.pos,
                    elt: None,
                })));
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
        self.push(Expr::Array(ArrayType { lbrack, len, elt }))
    }

    fn parse_array_field_or_type_instance(&mut self, x: Ident) -> (Option<Ident>, ExprId) {
        let lbrack = self.expect(Tk::Lbrack);
        let mut trailing_comma = NO_POS;
        let mark = self.expr_stack.len();
        if self.tok != Tk::Rbrack {
            self.expr_lev += 1;
            let first = self.parse_rhs();
            self.expr_stack.push(first);
            while self.tok == Tk::Comma {
                let comma = self.pos;
                self.next();
                if self.tok == Tk::Rbrack {
                    trailing_comma = comma;
                    break;
                }
                let e = self.parse_rhs();
                self.expr_stack.push(e);
            }
            self.expr_lev -= 1;
        }
        let rbrack = self.expect(Tk::Rbrack);
        let nargs = self.expr_stack.len() - mark;

        if nargs == 0 {
            let elt = self.parse_type();
            let arr = self.push(Expr::Array(ArrayType {
                lbrack,
                len: None,
                elt,
            }));
            return (Some(x), arr);
        }

        if nargs == 1
            && let Some(elt) = self.try_ident_or_type()
        {
            if trailing_comma.is_valid() {
                self.error(trailing_comma, "unexpected comma; expecting ]");
            }
            let len = self.expr_stack.pop().unwrap();
            let arr = self.push(Expr::Array(ArrayType {
                lbrack,
                len: Some(len),
                elt,
            }));
            return (Some(x), arr);
        }

        let xe = self.ident_expr(x);
        (None, self.pack_index_expr(xe, lbrack, mark, rbrack))
    }

    fn parse_field_decl(&mut self) -> FieldId {
        let doc = self.lead_comment;
        let mark = self.ident_stack.len();
        let typ: Option<ExprId>;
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
                        typ = Some(self.ident_expr(name));
                    }
                } else {
                    self.ident_stack.push(name);
                    while self.tok == Tk::Comma {
                        self.next();
                        let id = self.parse_ident();
                        self.ident_stack.push(id);
                    }
                    if self.ident_stack.len() - mark == 1 && self.tok == Tk::Lbrack {
                        let nm = self.ident_stack.pop().unwrap();
                        let (nm_out, ty) = self.parse_array_field_or_type_instance(nm);
                        typ = Some(ty);
                        if let Some(nm) = nm_out {
                            self.ident_stack.push(nm);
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
                typ = Some(self.push(Expr::Star(StarExpr { star, x: base })));
            }
            Tk::Lparen => {
                self.error(self.pos, "cannot parenthesize embedded type");
                self.next();
                if self.tok == Tk::Mul {
                    let star = self.pos;
                    self.next();
                    let inner = self.parse_qualified_ident(None);
                    typ = Some(self.push(Expr::Star(StarExpr { star, x: inner })));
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
                typ = Some(self.bad(pos, self.pos));
            }
        }

        let mut tag: Option<BasicLit> = None;
        if self.tok == Tk::String {
            tag = Some(BasicLit {
                value_pos: self.pos,
                value_end: self.scanner.end(),
                kind: self.tok,
                value: self.lit_text(),
            });
            self.next();
        }

        let comment = self.expect_semi();
        let names = self.take_idents(mark);
        self.ast.push_field(Field {
            doc,
            names,
            typ,
            tag,
            comment,
        })
    }

    fn parse_struct_type(&mut self) -> ExprId {
        let pos = self.expect(Tk::Struct);
        let lbrace = self.expect(Tk::Lbrace);
        let mark = self.field_stack.len();
        while matches!(self.tok, Tk::Ident | Tk::Mul | Tk::Lparen) {
            let f = self.parse_field_decl();
            self.field_stack.push(f);
        }
        let rbrace = self.expect(Tk::Rbrace);
        let list = self.take_fields(mark);
        let fields = self.ast.push_field_list(FieldList {
            opening: lbrace,
            list,
            closing: rbrace,
        });
        self.push(Expr::Struct(StructType {
            struct_pos: pos,
            fields,
            incomplete: false,
        }))
    }

    fn parse_pointer_type(&mut self) -> ExprId {
        let star = self.expect(Tk::Mul);
        let base = self.parse_type();
        self.push(Expr::Star(StarExpr { star, x: base }))
    }

    fn parse_dots_type(&mut self) -> ExprId {
        let pos = self.expect(Tk::Ellipsis);
        let elt = self.parse_type();
        self.push(Expr::Ellipsis(Ellipsis {
            ellipsis: pos,
            elt: Some(elt),
        }))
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
                        let x = nm.map(|n| self.ident_expr(n));
                        f.typ = Some(self.embedded_elem(x));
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
        typ0: Option<ExprId>,
        closing: Tk,
        dddok: bool,
    ) -> List<FieldId> {
        let tparams = closing == Tk::Rbrack;

        let mut pos0 = self.pos;
        if let Some(n) = &name0 {
            pos0 = n.name_pos;
        } else if let Some(t) = typ0 {
            pos0 = self.pos_of(t);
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
                list.push(par);
                if par.name.is_some() && par.typ.is_some() {
                    named += 1;
                }
                if par.typ.is_some() {
                    typed += 1;
                }
            }
            if !self.at_comma("parameter list", closing) {
                break;
            }
            self.next();
        }

        if list.is_empty() {
            return List::EMPTY;
        }

        let had_own_typ: Vec<bool> = list.iter().map(|p| p.typ.is_some()).collect();

        if named == 0 {
            for par in list.iter_mut() {
                if let Some(name_as_typ) = par.name.take() {
                    par.typ = Some(self.ast.push_expr(Expr::Ident(name_as_typ)));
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
            let mut typ: Option<ExprId> = None;
            let n = list.len();
            for i in 0..n {
                let idx = n - i - 1;
                if let Some(t) = list[idx].typ {
                    typ = Some(t);
                    if list[idx].name.is_none() {
                        let ep = self.pos_of(t);
                        err_pos = ep;
                        list[idx].name = Some(self.missing_ident(ep));
                    }
                } else if let Some(t) = typ {
                    list[idx].typ = Some(t);
                } else {
                    let ep = list[idx].name.unwrap().name_pos;
                    err_pos = ep;
                    list[idx].typ = Some(self.bad(ep, self.pos));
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

        // Check the use of `...`.
        let mut first = true;
        for i in 0..list.len() {
            let Some(t) = list[i].typ else { continue };
            let Expr::Ellipsis(Ellipsis { ellipsis, .. }) = self.expr(t) else {
                continue;
            };
            if !dddok || i + 1 < list.len() {
                if first {
                    first = false;
                    if dddok {
                        self.error(ellipsis, "can only use ... with final parameter");
                    } else {
                        self.error(ellipsis, "invalid use of ...");
                    }
                }
                let (fp, tp) = (self.pos_of(t), self.end_of(t));
                list[i].typ = Some(self.bad(fp, tp));
            }
        }

        let mark = self.field_stack.len();
        if named == 0 {
            for par in list {
                let f = self.ast.push_field(Field {
                    doc: None,
                    names: List::EMPTY,
                    typ: par.typ,
                    tag: None,
                    comment: None,
                });
                self.field_stack.push(f);
            }
            return self.take_fields(mark);
        }

        // Group consecutive parameters that share a type, as go/parser's
        // pointer identity does: right to left, a parameter with its own
        // type starts a group.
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
            let typ = list[i].typ;
            let names_mark = self.ident_stack.len();
            let mut j = i;
            while j < n && groups[j] == g {
                let name = list[j].name.unwrap_or_else(|| self.missing_ident(NO_POS));
                self.ident_stack.push(name);
                j += 1;
            }
            let names = self.take_idents(names_mark);
            let f = self.ast.push_field(Field {
                doc: None,
                names,
                typ,
                tag: None,
                comment: None,
            });
            self.field_stack.push(f);
            i = j;
        }
        self.take_fields(mark)
    }

    fn parse_type_parameters(&mut self) -> Option<FieldListId> {
        let lbrack = self.expect(Tk::Lbrack);
        let mut list = List::EMPTY;
        if self.tok != Tk::Rbrack {
            list = self.parse_parameter_list(None, None, Tk::Rbrack, false);
        }
        let rbrack = self.expect(Tk::Rbrack);
        if list.is_empty() {
            self.error(rbrack, "empty type parameter list");
            return None;
        }
        Some(self.ast.push_field_list(FieldList {
            opening: lbrack,
            list,
            closing: rbrack,
        }))
    }

    fn parse_parameters(&mut self, result: bool) -> Option<FieldListId> {
        if !result || self.tok == Tk::Lparen {
            let lparen = self.expect(Tk::Lparen);
            let mut list = List::EMPTY;
            if self.tok != Tk::Rparen {
                list = self.parse_parameter_list(None, None, Tk::Rparen, !result);
            }
            let rparen = self.expect(Tk::Rparen);
            return Some(self.ast.push_field_list(FieldList {
                opening: lparen,
                list,
                closing: rparen,
            }));
        }

        if let Some(typ) = self.try_ident_or_type() {
            let field = self.ast.push_field(Field {
                doc: None,
                names: List::EMPTY,
                typ: Some(typ),
                tag: None,
                comment: None,
            });
            let list = self.ast.push_list([field]);
            return Some(self.ast.push_field_list(FieldList {
                opening: NO_POS,
                list,
                closing: NO_POS,
            }));
        }

        None
    }

    fn parse_func_type(&mut self) -> FuncType {
        let pos = self.expect(Tk::Func);
        if self.tok == Tk::Lbrack
            && let Some(tp) = self.parse_type_parameters()
        {
            let opening = self.ast.field_list(tp).opening;
            self.error(opening, "function type must have no type parameters");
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

    /// `parseMethodSpec`: the field, not yet stored, so the caller can
    /// complete it.
    fn parse_method_spec(&mut self) -> Field {
        let doc = self.lead_comment;
        let mut names = List::EMPTY;
        let typ: Option<ExprId>;
        let x = self.parse_type_name(None);
        match self.expr(x) {
            Expr::Ident(ident) => {
                if self.tok == Tk::Lbrack {
                    let lbrack = self.pos;
                    self.next();
                    self.expr_lev += 1;
                    let x2 = self.parse_expr();
                    self.expr_lev -= 1;
                    match self.expr(x2) {
                        Expr::Ident(name0) if self.tok != Tk::Comma && self.tok != Tk::Rbrack => {
                            let _ = self.parse_parameter_list(Some(name0), None, Tk::Rbrack, false);
                            let _ = self.expect(Tk::Rbrack);
                            self.error(lbrack, "interface method must have no type parameters");
                            let params = self.parse_parameters(false);
                            let results = self.parse_parameters(true);
                            names = self.ast.push_list([ident]);
                            typ = Some(self.push(Expr::Func(FuncType {
                                func: NO_POS,
                                type_params: None,
                                params,
                                results,
                            })));
                        }
                        _ => {
                            let mark = self.expr_stack.len();
                            self.expr_stack.push(x2);
                            if self.at_comma("type argument list", Tk::Rbrack) {
                                self.expr_lev += 1;
                                self.next();
                                while self.tok != Tk::Rbrack && self.tok != Tk::Eof {
                                    let t = self.parse_type();
                                    self.expr_stack.push(t);
                                    if !self.at_comma("type argument list", Tk::Rbrack) {
                                        break;
                                    }
                                    self.next();
                                }
                                self.expr_lev -= 1;
                            }
                            let rbrack = self.expect_closing(Tk::Rbrack, "type argument list");
                            typ = Some(self.pack_index_expr(x, lbrack, mark, rbrack));
                        }
                    }
                } else if self.tok == Tk::Lparen {
                    let params = self.parse_parameters(false);
                    let results = self.parse_parameters(true);
                    names = self.ast.push_list([ident]);
                    typ = Some(self.push(Expr::Func(FuncType {
                        func: NO_POS,
                        type_params: None,
                        params,
                        results,
                    })));
                } else {
                    typ = Some(x);
                }
            }
            _ => {
                let mut t = x;
                if self.tok == Tk::Lbrack {
                    t = self.parse_type_instance(t);
                }
                typ = Some(t);
            }
        }

        Field {
            doc,
            names,
            typ,
            tag: None,
            comment: None,
        }
    }

    fn embedded_elem(&mut self, x: Option<ExprId>) -> ExprId {
        let mut x = match x {
            Some(x) => x,
            None => self.embedded_term(),
        };
        while self.tok == Tk::Or {
            let op_pos = self.pos;
            self.next();
            let y = self.embedded_term();
            x = self.push(Expr::Binary(BinaryExpr {
                x,
                op_pos,
                op: Tk::Or,
                y,
            }));
        }
        x
    }

    fn embedded_term(&mut self) -> ExprId {
        if self.tok == Tk::Tilde {
            let op_pos = self.pos;
            self.next();
            let x = self.parse_type();
            return self.push(Expr::Unary(UnaryExpr {
                op_pos,
                op: Tk::Tilde,
                x,
            }));
        }
        match self.try_ident_or_type() {
            Some(t) => t,
            None => {
                let pos = self.pos;
                self.error_expected(pos, "~ term or type");
                self.advance(tok_expr_end);
                self.bad(pos, self.pos)
            }
        }
    }

    fn parse_interface_type(&mut self) -> ExprId {
        let pos = self.expect(Tk::Interface);
        let lbrace = self.expect(Tk::Lbrace);
        let mark = self.field_stack.len();
        loop {
            let field = if self.tok == Tk::Ident {
                let mut f = self.parse_method_spec();
                if f.names.is_empty() {
                    f.typ = Some(self.embedded_elem(f.typ));
                }
                f.comment = self.expect_semi();
                f
            } else if self.tok == Tk::Tilde {
                let typ = self.embedded_elem(None);
                let comment = self.expect_semi();
                Field {
                    doc: None,
                    names: List::EMPTY,
                    typ: Some(typ),
                    tag: None,
                    comment,
                }
            } else if let Some(t) = self.try_ident_or_type() {
                let typ = self.embedded_elem(Some(t));
                let comment = self.expect_semi();
                Field {
                    doc: None,
                    names: List::EMPTY,
                    typ: Some(typ),
                    tag: None,
                    comment,
                }
            } else {
                break;
            };
            let id = self.ast.push_field(field);
            self.field_stack.push(id);
        }
        let rbrace = self.expect(Tk::Rbrace);
        let list = self.take_fields(mark);
        let methods = self.ast.push_field_list(FieldList {
            opening: lbrace,
            list,
            closing: rbrace,
        });
        self.push(Expr::Interface(InterfaceType {
            interface: pos,
            methods,
            incomplete: false,
        }))
    }

    fn parse_map_type(&mut self) -> ExprId {
        let pos = self.expect(Tk::Map);
        self.expect(Tk::Lbrack);
        let key = self.parse_type();
        self.expect(Tk::Rbrack);
        let value = self.parse_type();
        self.push(Expr::Map(MapType {
            map: pos,
            key,
            value,
        }))
    }

    fn parse_chan_type(&mut self) -> ExprId {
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
        self.push(Expr::Chan(ChanType {
            begin: pos,
            arrow,
            dir,
            value,
        }))
    }

    fn parse_type_instance(&mut self, typ: ExprId) -> ExprId {
        let opening = self.expect(Tk::Lbrack);
        self.expr_lev += 1;
        let mark = self.expr_stack.len();
        while self.tok != Tk::Rbrack && self.tok != Tk::Eof {
            let t = self.parse_type();
            self.expr_stack.push(t);
            if !self.at_comma("type argument list", Tk::Rbrack) {
                break;
            }
            self.next();
        }
        self.expr_lev -= 1;
        let closing = self.expect_closing(Tk::Rbrack, "type argument list");
        if self.expr_stack.len() == mark {
            self.error_expected(closing, "type argument list");
            let index = self.bad(Pos(opening.0 + 1), closing);
            return self.push(Expr::Index(IndexExpr {
                x: typ,
                lbrack: opening,
                index,
                rbrack: closing,
            }));
        }
        self.pack_index_expr(typ, opening, mark, closing)
    }

    fn try_ident_or_type(&mut self) -> Option<ExprId> {
        self.inc_nest_lev();
        let r = self.try_ident_or_type_inner();
        self.dec_nest_lev();
        r
    }

    fn try_ident_or_type_inner(&mut self) -> Option<ExprId> {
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
            Tk::Func => {
                let typ = self.parse_func_type();
                Some(self.push(Expr::Func(typ)))
            }
            Tk::Interface => Some(self.parse_interface_type()),
            Tk::Map => Some(self.parse_map_type()),
            Tk::Chan | Tk::Arrow => Some(self.parse_chan_type()),
            Tk::Lparen => {
                let lparen = self.pos;
                self.next();
                let x = self.parse_type();
                let rparen = self.expect(Tk::Rparen);
                Some(self.push(Expr::Paren(ParenExpr { lparen, x, rparen })))
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------------
    // Blocks and expressions.

    fn parse_stmt_list(&mut self) -> List<StmtId> {
        let mark = self.stmt_stack.len();
        while !matches!(self.tok, Tk::Case | Tk::Default | Tk::Rbrace | Tk::Eof) {
            let s = self.parse_stmt();
            self.stmt_stack.push(s);
        }
        self.take_stmts(mark)
    }

    fn parse_block_stmt(&mut self) -> BlockId {
        let lbrace = self.expect(Tk::Lbrace);
        let list = self.parse_stmt_list();
        let rbrace = self.expect2(Tk::Rbrace);
        self.ast.push_block(BlockStmt {
            lbrace,
            list,
            rbrace,
        })
    }

    fn parse_func_type_or_lit(&mut self) -> ExprId {
        let typ = self.parse_func_type();
        if self.tok != Tk::Lbrace {
            return self.push(Expr::Func(typ));
        }
        self.expr_lev += 1;
        let body = self.parse_block_stmt();
        self.expr_lev -= 1;
        self.push(Expr::FuncLit(FuncLit { typ, body }))
    }

    fn parse_operand(&mut self) -> ExprId {
        match self.tok {
            Tk::Ident => {
                let id = self.parse_ident();
                self.ident_expr(id)
            }
            Tk::Int | Tk::Float | Tk::Imag | Tk::Char | Tk::String => {
                let x = BasicLit {
                    value_pos: self.pos,
                    value_end: self.scanner.end(),
                    kind: self.tok,
                    value: self.lit_text(),
                };
                self.next();
                self.push(Expr::BasicLit(x))
            }
            Tk::Lparen => {
                let lparen = self.pos;
                self.next();
                self.expr_lev += 1;
                let x = self.parse_rhs();
                self.expr_lev -= 1;
                let rparen = self.expect(Tk::Rparen);
                self.push(Expr::Paren(ParenExpr { lparen, x, rparen }))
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
                self.bad(pos, self.pos)
            }
        }
    }

    fn parse_type_assertion(&mut self, x: ExprId) -> ExprId {
        let lparen = self.expect(Tk::Lparen);
        let typ = if self.tok == Tk::Type {
            self.next();
            None
        } else {
            Some(self.parse_type())
        };
        let rparen = self.expect(Tk::Rparen);
        self.push(Expr::TypeAssert(TypeAssertExpr {
            x,
            lparen,
            typ,
            rparen,
        }))
    }

    fn parse_index_or_slice_or_instance(&mut self, x: ExprId) -> ExprId {
        let lbrack = self.expect(Tk::Lbrack);
        if self.tok == Tk::Rbrack {
            self.error_expected(self.pos, "operand");
            let rbrack = self.pos;
            self.next();
            let index = self.bad(rbrack, rbrack);
            return self.push(Expr::Index(IndexExpr {
                x,
                lbrack,
                index,
                rbrack,
            }));
        }
        self.expr_lev += 1;

        let mut index: [Option<ExprId>; 3] = [None, None, None];
        let mut colons: [Pos; 2] = [NO_POS, NO_POS];
        let mark = self.expr_stack.len();
        let mut list = false;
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
                list = true;
                let first = index[0].take().unwrap();
                self.expr_stack.push(first);
                while self.tok == Tk::Comma {
                    self.next();
                    if self.tok != Tk::Rbrack && self.tok != Tk::Eof {
                        let t = self.parse_type();
                        self.expr_stack.push(t);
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
                    index[1] = Some(self.bad(Pos(colons[0].0 + 1), colons[1]));
                }
                if index[2].is_none() {
                    self.error(colons[1], "final index required in 3-index slice");
                    index[2] = Some(self.bad(Pos(colons[1].0 + 1), rbrack));
                }
            }
            let [low, high, max] = index;
            return self.push(Expr::Slice(SliceExpr {
                x,
                lbrack,
                low,
                high,
                max,
                slice3,
                rbrack,
            }));
        }

        if !list {
            let idx = index[0].take().unwrap();
            return self.push(Expr::Index(IndexExpr {
                x,
                lbrack,
                index: idx,
                rbrack,
            }));
        }

        self.pack_index_expr(x, lbrack, mark, rbrack)
    }

    fn parse_call_or_conversion(&mut self, fun: ExprId) -> ExprId {
        let lparen = self.expect(Tk::Lparen);
        self.expr_lev += 1;
        let mark = self.expr_stack.len();
        let mut ellipsis = NO_POS;
        while self.tok != Tk::Rparen && self.tok != Tk::Eof && !ellipsis.is_valid() {
            let arg = self.parse_rhs();
            self.expr_stack.push(arg);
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
        let args = self.take_exprs(mark);
        self.push(Expr::Call(CallExpr {
            fun,
            lparen,
            args,
            ellipsis,
            rparen,
        }))
    }

    fn parse_value(&mut self) -> ExprId {
        if self.tok == Tk::Lbrace {
            return self.parse_literal_value(None);
        }
        self.parse_expr()
    }

    fn parse_element(&mut self) -> ExprId {
        let x = self.parse_value();
        if self.tok == Tk::Colon {
            let colon = self.pos;
            self.next();
            let value = self.parse_value();
            return self.push(Expr::KeyValue(KeyValueExpr {
                key: x,
                colon,
                value,
            }));
        }
        x
    }

    fn parse_literal_value(&mut self, typ: Option<ExprId>) -> ExprId {
        self.inc_nest_lev();
        let r = self.parse_literal_value_inner(typ);
        self.dec_nest_lev();
        r
    }

    fn parse_literal_value_inner(&mut self, typ: Option<ExprId>) -> ExprId {
        let lbrace = self.expect(Tk::Lbrace);
        let mark = self.expr_stack.len();
        self.expr_lev += 1;
        if self.tok != Tk::Rbrace {
            while self.tok != Tk::Rbrace && self.tok != Tk::Eof {
                let e = self.parse_element();
                self.expr_stack.push(e);
                if !self.at_comma("composite literal", Tk::Rbrace) {
                    break;
                }
                self.next();
            }
        }
        self.expr_lev -= 1;
        let rbrace = self.expect_closing(Tk::Rbrace, "composite literal");
        let elts = self.take_exprs(mark);
        self.push(Expr::CompositeLit(CompositeLit {
            typ,
            lbrace,
            elts,
            rbrace,
            incomplete: false,
        }))
    }

    fn parse_primary_expr(&mut self, x: Option<ExprId>) -> ExprId {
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
                            let sel = self.parse_ident();
                            x = self.push(Expr::Selector(SelectorExpr { x, sel }));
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
                            let sel = self.missing_ident(pos);
                            x = self.push(Expr::Selector(SelectorExpr { x, sel }));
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
                    let t = self.unparen(x);
                    let composite = match self.expr(t) {
                        Expr::Bad(BadExpr { .. })
                        | Expr::Ident(_)
                        | Expr::Selector(SelectorExpr { .. })
                        | Expr::Index(IndexExpr { .. })
                        | Expr::IndexList(IndexListExpr { .. }) => self.expr_lev >= 0,
                        Expr::Array(ArrayType { .. })
                        | Expr::Struct(StructType { .. })
                        | Expr::Map(MapType { .. }) => true,
                        _ => false,
                    };
                    if !composite {
                        self.nest_lev -= n;
                        return x;
                    }
                    if matches!(self.expr(x), Expr::Paren(ParenExpr { .. })) {
                        let tpos = self.pos_of(t);
                        self.error(tpos, "cannot parenthesize type in composite literal");
                    }
                    x = self.parse_literal_value(Some(x));
                }
                _ => {
                    self.nest_lev -= n;
                    return x;
                }
            }
        }
    }

    fn parse_unary_expr(&mut self) -> ExprId {
        self.inc_nest_lev();
        let r = self.parse_unary_expr_inner();
        self.dec_nest_lev();
        r
    }

    fn parse_unary_expr_inner(&mut self) -> ExprId {
        match self.tok {
            Tk::Add | Tk::Sub | Tk::Not | Tk::Xor | Tk::And | Tk::Tilde => {
                let pos = self.pos;
                let op = self.tok;
                self.next();
                let x = self.parse_unary_expr();
                self.push(Expr::Unary(UnaryExpr { op_pos: pos, op, x }))
            }
            Tk::Arrow => {
                let arrow = self.pos;
                self.next();
                let x = self.parse_unary_expr();
                if matches!(self.expr(x), Expr::Chan(ChanType { .. })) {
                    let (final_arrow, dir) = self.reassoc_chan(x, arrow);
                    if dir == CHAN_SEND {
                        self.error_expected(final_arrow, "channel type");
                    }
                    x
                } else {
                    self.push(Expr::Unary(UnaryExpr {
                        op_pos: arrow,
                        op: Tk::Arrow,
                        x,
                    }))
                }
            }
            Tk::Mul => {
                let star = self.pos;
                self.next();
                let x = self.parse_unary_expr();
                self.push(Expr::Star(StarExpr { star, x }))
            }
            _ => self.parse_primary_expr(None),
        }
    }

    /// Re-associates a parsed `<-` with a channel type, in place, as the loop
    /// in go/parser's parseUnaryExpr does. Returns the trailing arrow's
    /// position and the direction the loop ends on.
    fn reassoc_chan(&mut self, cur: ExprId, mut arrow: Pos) -> (Pos, i32) {
        let Expr::Chan(ChanType {
            arrow: t_arrow,
            dir,
            value,
            ..
        }) = self.expr(cur)
        else {
            return (arrow, CHAN_SEND);
        };
        if dir == CHAN_RECV {
            self.error_expected(t_arrow, "'chan'");
        }
        self.ast.exprs[cur.index()] = Expr::Chan(ChanType {
            begin: arrow,
            arrow,
            dir: CHAN_RECV,
            value,
        });
        arrow = t_arrow;
        if dir == CHAN_SEND {
            self.reassoc_chan(value, arrow)
        } else {
            (arrow, dir)
        }
    }

    fn tok_prec(&self) -> (Tk, i32) {
        let mut tok = self.tok;
        if self.in_rhs && tok == Tk::Assign {
            tok = Tk::Eql;
        }
        (tok, tok.precedence())
    }

    fn parse_binary_expr(&mut self, x: Option<ExprId>, prec1: i32) -> ExprId {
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
            let op_pos = self.expect(op);
            let y = self.parse_binary_expr(None, oprec + 1);
            x = self.push(Expr::Binary(BinaryExpr { x, op_pos, op, y }));
        }
    }

    fn parse_expr(&mut self) -> ExprId {
        self.parse_binary_expr(None, crate::token::LOWEST_PREC + 1)
    }

    fn parse_rhs(&mut self) -> ExprId {
        let old = self.in_rhs;
        self.in_rhs = true;
        let x = self.parse_expr();
        self.in_rhs = old;
        x
    }

    // ------------------------------------------------------------------
    // Statements.

    fn parse_simple_stmt(&mut self, mode: i32) -> (StmtId, bool) {
        // The left-hand side stays on the stack until it is known to be a
        // list (an assignment): most statements are one expression.
        let mark = self.stack_list(false);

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
            let rhs;
            let mut is_range = false;
            if mode == RANGE_OK && self.tok == Tk::Range && (tok == Tk::Define || tok == Tk::Assign)
            {
                let rpos = self.pos;
                self.next();
                let rx = self.parse_rhs();
                let range = self.push(Expr::Unary(UnaryExpr {
                    op_pos: rpos,
                    op: Tk::Range,
                    x: rx,
                }));
                rhs = self.ast.push_list([range]);
                is_range = true;
            } else {
                rhs = self.parse_list(true);
            }
            let lhs = self.take_exprs(mark);
            let s = self.stmt(Stmt::Assign(AssignStmt {
                lhs,
                tok_pos: pos,
                tok,
                rhs,
            }));
            return (s, is_range);
        }

        let x0 = self.expr_stack[mark];
        if self.expr_stack.len() - mark > 1 {
            let p = self.pos_of(x0);
            self.error_expected(p, "1 expression");
        }
        self.expr_stack.truncate(mark);

        match self.tok {
            Tk::Colon => {
                let colon = self.pos;
                self.next();
                if let (LABEL_OK, Expr::Ident(label)) = (mode, self.expr(x0)) {
                    let stmt = self.parse_stmt();
                    let s = self.stmt(Stmt::Labeled(LabeledStmt { label, colon, stmt }));
                    return (s, false);
                }
                self.error(colon, "illegal label declaration");
                let from = self.pos_of(x0);
                let s = self.stmt(Stmt::Bad(BadStmt {
                    from,
                    to: Pos(colon.0 + 1),
                }));
                (s, false)
            }
            Tk::Arrow => {
                let arrow = self.pos;
                self.next();
                let value = self.parse_rhs();
                let s = self.stmt(Stmt::Send(SendStmt {
                    chan: x0,
                    arrow,
                    value,
                }));
                (s, false)
            }
            Tk::Inc | Tk::Dec => {
                let tok = self.tok;
                let tok_pos = self.pos;
                let s = self.stmt(Stmt::IncDec(IncDecStmt {
                    x: x0,
                    tok_pos,
                    tok,
                }));
                self.next();
                (s, false)
            }
            _ => (self.stmt(Stmt::Expr(ExprStmt { x: x0 })), false),
        }
    }

    /// `parseCallExpr`: the call expression, when the expression is one.
    fn parse_call_expr(&mut self, call_type: &str) -> Option<ExprId> {
        let mut x = self.parse_rhs();
        if matches!(self.expr(x), Expr::Paren(ParenExpr { .. })) {
            let xpos = self.pos_of(x);
            self.error(
                xpos,
                format!("expression in {call_type} must not be parenthesized"),
            );
            x = self.unparen(x);
        }
        match self.expr(x) {
            Expr::Call(_) => Some(x),
            Expr::Bad(BadExpr { .. }) => None,
            _ => {
                let endp = self.safe_pos(self.end_of(x));
                self.error(
                    endp,
                    format!("expression in {call_type} must be function call"),
                );
                None
            }
        }
    }

    fn parse_go_defer_stmt(&mut self, defer: bool) -> StmtId {
        let (tok, name, len) = if defer {
            (Tk::Defer, "defer", 5)
        } else {
            (Tk::Go, "go", 2)
        };
        let pos = self.expect(tok);
        let call = self.parse_call_expr(name);
        self.expect_semi();
        match call {
            Some(call) if defer => self.stmt(Stmt::Defer(DeferStmt { defer: pos, call })),
            Some(call) => self.stmt(Stmt::Go(GoStmt { go: pos, call })),
            None => self.stmt(Stmt::Bad(BadStmt {
                from: pos,
                to: Pos(pos.0 + len),
            })),
        }
    }

    fn parse_return_stmt(&mut self) -> StmtId {
        let pos = self.pos;
        self.expect(Tk::Return);
        let mut results = List::EMPTY;
        if self.tok != Tk::Semicolon && self.tok != Tk::Rbrace {
            results = self.parse_list(true);
        }
        self.expect_semi();
        self.stmt(Stmt::Return(ReturnStmt {
            return_pos: pos,
            results,
        }))
    }

    fn parse_branch_stmt(&mut self, tok: Tk) -> StmtId {
        let pos = self.expect(tok);
        let mut label = None;
        if tok == Tk::Goto || ((tok == Tk::Continue || tok == Tk::Break) && self.tok == Tk::Ident) {
            label = Some(self.parse_ident());
        }
        self.expect_semi();
        self.stmt(Stmt::Branch(BranchStmt {
            tok_pos: pos,
            tok,
            label,
        }))
    }

    fn make_expr(&mut self, s: Option<StmtId>, want: &str) -> Option<ExprId> {
        let s = s?;
        if let Stmt::Expr(ExprStmt { x }) = *self.ast.stmt(s) {
            return Some(x);
        }
        let found = if matches!(self.ast.stmt(s), Stmt::Assign(AssignStmt { .. })) {
            "assignment"
        } else {
            "simple statement"
        };
        let sp = self.ast.stmt_pos(s);
        let se = self.ast.stmt_end(s);
        self.error(
            sp,
            format!(
                "expected {want}, found {found} (missing parentheses around composite literal?)"
            ),
        );
        let to = self.safe_pos(se);
        Some(self.bad(sp, to))
    }

    fn parse_if_header(&mut self) -> (Option<StmtId>, ExprId) {
        if self.tok == Tk::Lbrace {
            self.error(self.pos, "missing condition in if statement");
            let cond = self.bad(self.pos, self.pos);
            return (None, cond);
        }

        let prev_lev = self.expr_lev;
        self.expr_lev = -1;

        let mut init: Option<StmtId> = None;
        if self.tok != Tk::Semicolon {
            if self.tok == Tk::Var {
                self.next();
                self.error(self.pos, "var declaration not allowed in if initializer");
            }
            init = Some(self.parse_simple_stmt(BASIC).0);
        }

        let mut cond_stmt: Option<StmtId> = None;
        let mut semi_pos = NO_POS;
        let mut semi_newline = false;
        if self.tok != Tk::Lbrace {
            if self.tok == Tk::Semicolon {
                semi_pos = self.pos;
                semi_newline = self.lit == "\n";
                self.next();
            } else {
                self.expect(Tk::Semicolon);
            }
            if self.tok != Tk::Lbrace {
                cond_stmt = Some(self.parse_simple_stmt(BASIC).0);
            }
        } else {
            cond_stmt = init.take();
        }

        let mut cond: Option<ExprId> = None;
        if cond_stmt.is_some() {
            cond = self.make_expr(cond_stmt, "boolean expression");
        } else if semi_pos.is_valid() {
            if semi_newline {
                self.error(semi_pos, "unexpected newline, expecting { after if clause");
            } else {
                self.error(semi_pos, "missing condition in if statement");
            }
        }

        let cond = match cond {
            Some(c) => c,
            None => self.bad(self.pos, self.pos),
        };
        self.expr_lev = prev_lev;
        (init, cond)
    }

    fn parse_if_stmt(&mut self) -> StmtId {
        self.inc_nest_lev();
        let r = self.parse_if_stmt_inner();
        self.dec_nest_lev();
        r
    }

    fn parse_if_stmt_inner(&mut self) -> StmtId {
        let pos = self.expect(Tk::If);
        let (init, cond) = self.parse_if_header();
        let body = self.parse_block_stmt();
        let mut els: Option<StmtId> = None;
        if self.tok == Tk::Else {
            self.next();
            match self.tok {
                Tk::If => {
                    els = Some(self.parse_if_stmt());
                }
                Tk::Lbrace => {
                    let b = self.parse_block_stmt();
                    self.expect_semi();
                    els = Some(self.stmt(Stmt::Block(b)));
                }
                _ => {
                    self.error_expected(self.pos, "if statement or block");
                    els = Some(self.stmt(Stmt::Bad(BadStmt {
                        from: self.pos,
                        to: self.pos,
                    })));
                }
            }
        } else {
            self.expect_semi();
        }
        self.stmt(Stmt::If(IfStmt {
            if_pos: pos,
            init,
            cond,
            body,
            els,
        }))
    }

    fn parse_case_clause(&mut self) -> StmtId {
        let pos = self.pos;
        let mut list = List::EMPTY;
        if self.tok == Tk::Case {
            self.next();
            list = self.parse_list(true);
        } else {
            self.expect(Tk::Default);
        }
        let colon = self.expect(Tk::Colon);
        let body = self.parse_stmt_list();
        self.stmt(Stmt::CaseClause(CaseClause {
            case: pos,
            list,
            colon,
            body,
        }))
    }

    fn is_type_switch_assert(&self, x: ExprId) -> bool {
        matches!(
            self.expr(x),
            Expr::TypeAssert(TypeAssertExpr { typ: None, .. })
        )
    }

    fn is_type_switch_guard(&mut self, s: Option<StmtId>) -> bool {
        let Some(s) = s else { return false };
        match *self.ast.stmt(s) {
            Stmt::Expr(ExprStmt { x }) => self.is_type_switch_assert(x),
            Stmt::Assign(AssignStmt {
                lhs,
                tok_pos,
                tok,
                rhs,
            }) if lhs.len() == 1
                && rhs.len() == 1
                && self.is_type_switch_assert(self.ast.list(rhs)[0]) =>
            {
                match tok {
                    Tk::Assign => {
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

    fn parse_switch_stmt(&mut self) -> StmtId {
        let pos = self.expect(Tk::Switch);

        let mut s1: Option<StmtId> = None;
        let mut s2: Option<StmtId> = None;
        if self.tok != Tk::Lbrace {
            let prev = self.expr_lev;
            self.expr_lev = -1;
            if self.tok != Tk::Semicolon {
                s2 = Some(self.parse_simple_stmt(BASIC).0);
            }
            if self.tok == Tk::Semicolon {
                self.next();
                s1 = s2.take();
                if self.tok != Tk::Lbrace {
                    s2 = Some(self.parse_simple_stmt(BASIC).0);
                }
            }
            self.expr_lev = prev;
        }

        let type_switch = self.is_type_switch_guard(s2);
        let lbrace = self.expect(Tk::Lbrace);
        let mark = self.stmt_stack.len();
        while self.tok == Tk::Case || self.tok == Tk::Default {
            let c = self.parse_case_clause();
            self.stmt_stack.push(c);
        }
        let rbrace = self.expect(Tk::Rbrace);
        self.expect_semi();
        let list = self.take_stmts(mark);
        let body = self.ast.push_block(BlockStmt {
            lbrace,
            list,
            rbrace,
        });

        if type_switch {
            self.stmt(Stmt::TypeSwitch(TypeSwitchStmt {
                switch: pos,
                init: s1,
                assign: s2.unwrap(),
                body,
            }))
        } else {
            let tag = self.make_expr(s2, "switch expression");
            self.stmt(Stmt::Switch(SwitchStmt {
                switch: pos,
                init: s1,
                tag,
                body,
            }))
        }
    }

    fn parse_comm_clause(&mut self) -> StmtId {
        let pos = self.pos;
        let mut comm: Option<StmtId> = None;
        if self.tok == Tk::Case {
            self.next();
            let mark = self.stack_list(false);
            let x0 = self.expr_stack[mark];
            let n = self.expr_stack.len() - mark;
            if self.tok == Tk::Arrow {
                if n > 1 {
                    let p = self.pos_of(x0);
                    self.error_expected(p, "1 expression");
                }
                self.expr_stack.truncate(mark);
                let arrow = self.pos;
                self.next();
                let value = self.parse_rhs();
                comm = Some(self.stmt(Stmt::Send(SendStmt {
                    chan: x0,
                    arrow,
                    value,
                })));
            } else {
                let tok = self.tok;
                if tok == Tk::Assign || tok == Tk::Define {
                    if n > 2 {
                        let p = self.pos_of(x0);
                        self.error_expected(p, "1 or 2 expressions");
                        self.expr_stack.truncate(mark + 2);
                    }
                    let pos2 = self.pos;
                    self.next();
                    let r = self.parse_rhs();
                    let lhs = self.take_exprs(mark);
                    let rhs = self.ast.push_list([r]);
                    comm = Some(self.stmt(Stmt::Assign(AssignStmt {
                        lhs,
                        tok_pos: pos2,
                        tok,
                        rhs,
                    })));
                } else {
                    if n > 1 {
                        let p = self.pos_of(x0);
                        self.error_expected(p, "1 expression");
                    }
                    self.expr_stack.truncate(mark);
                    comm = Some(self.stmt(Stmt::Expr(ExprStmt { x: x0 })));
                }
            }
        } else {
            self.expect(Tk::Default);
        }

        let colon = self.expect(Tk::Colon);
        let body = self.parse_stmt_list();
        self.stmt(Stmt::CommClause(CommClause {
            case: pos,
            comm,
            colon,
            body,
        }))
    }

    fn parse_select_stmt(&mut self) -> StmtId {
        let pos = self.expect(Tk::Select);
        let lbrace = self.expect(Tk::Lbrace);
        let mark = self.stmt_stack.len();
        while self.tok == Tk::Case || self.tok == Tk::Default {
            let c = self.parse_comm_clause();
            self.stmt_stack.push(c);
        }
        let rbrace = self.expect(Tk::Rbrace);
        self.expect_semi();
        let list = self.take_stmts(mark);
        let body = self.ast.push_block(BlockStmt {
            lbrace,
            list,
            rbrace,
        });
        self.stmt(Stmt::Select(SelectStmt { select: pos, body }))
    }

    fn parse_for_stmt(&mut self) -> StmtId {
        let pos = self.expect(Tk::For);

        let mut s1: Option<StmtId> = None;
        let mut s2: Option<StmtId> = None;
        let mut s3: Option<StmtId> = None;
        let mut is_range = false;
        if self.tok != Tk::Lbrace {
            let prev = self.expr_lev;
            self.expr_lev = -1;
            if self.tok != Tk::Semicolon {
                if self.tok == Tk::Range {
                    let rpos = self.pos;
                    self.next();
                    let rx = self.parse_rhs();
                    let range = self.push(Expr::Unary(UnaryExpr {
                        op_pos: rpos,
                        op: Tk::Range,
                        x: rx,
                    }));
                    let rhs = self.ast.push_list([range]);
                    s2 = Some(self.stmt(Stmt::Assign(AssignStmt {
                        lhs: List::EMPTY,
                        tok_pos: NO_POS,
                        tok: Tk::Illegal,
                        rhs,
                    })));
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
                if self.tok != Tk::Semicolon {
                    s2 = Some(self.parse_simple_stmt(BASIC).0);
                }
                self.expect_semi();
                if self.tok != Tk::Lbrace {
                    s3 = Some(self.parse_simple_stmt(BASIC).0);
                }
            }
            self.expr_lev = prev;
        }

        let body = self.parse_block_stmt();
        self.expect_semi();

        if is_range {
            let Stmt::Assign(AssignStmt {
                lhs,
                tok_pos,
                tok,
                rhs,
            }) = *self.ast.stmt(s2.unwrap())
            else {
                unreachable!()
            };
            let lhs_items = self.ast.list(lhs);
            let (key, value) = match lhs_items.len() {
                0 => (None, None),
                1 => (Some(lhs_items[0]), None),
                2 => (Some(lhs_items[0]), Some(lhs_items[1])),
                n => {
                    let errp = self.pos_of(lhs_items[n - 1]);
                    self.error_expected(errp, "at most 2 expressions");
                    let to = self.safe_pos(self.ast.block_end(body));
                    return self.stmt(Stmt::Bad(BadStmt { from: pos, to }));
                }
            };
            let range_expr = self.ast.list(rhs)[0];
            let range = self.pos_of(range_expr);
            let Expr::Unary(UnaryExpr { x, .. }) = self.expr(range_expr) else {
                unreachable!()
            };
            return self.stmt(Stmt::Range(RangeStmt {
                for_pos: pos,
                key,
                value,
                tok_pos,
                tok,
                range,
                x,
                body,
            }));
        }

        let cond = self.make_expr(s2, "boolean or range expression");
        self.stmt(Stmt::For(ForStmt {
            for_pos: pos,
            init: s1,
            cond,
            post: s3,
            body,
        }))
    }

    fn parse_stmt(&mut self) -> StmtId {
        self.inc_nest_lev();
        let r = self.parse_stmt_inner();
        self.dec_nest_lev();
        r
    }

    fn parse_stmt_inner(&mut self) -> StmtId {
        match self.tok {
            Tk::Const | Tk::Type | Tk::Var => {
                let d = self.parse_decl(tok_stmt_start);
                self.stmt(Stmt::Decl(DeclStmt { decl: d }))
            }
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
                if !matches!(self.ast.stmt(s), Stmt::Labeled(LabeledStmt { .. })) {
                    self.expect_semi();
                }
                s
            }
            Tk::Go => self.parse_go_defer_stmt(false),
            Tk::Defer => self.parse_go_defer_stmt(true),
            Tk::Return => self.parse_return_stmt(),
            Tk::Break | Tk::Continue | Tk::Goto | Tk::Fallthrough => {
                let tok = self.tok;
                self.parse_branch_stmt(tok)
            }
            Tk::Lbrace => {
                let b = self.parse_block_stmt();
                self.expect_semi();
                self.stmt(Stmt::Block(b))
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
                self.stmt(s)
            }
            Tk::Rbrace => self.stmt(Stmt::Empty(EmptyStmt {
                semicolon: self.pos,
                implicit: true,
            })),
            _ => {
                let pos = self.pos;
                self.error_expected(pos, "statement");
                self.advance(tok_stmt_start);
                self.stmt(Stmt::Bad(BadStmt {
                    from: pos,
                    to: self.pos,
                }))
            }
        }
    }

    // ------------------------------------------------------------------
    // Declarations.

    fn parse_spec(&mut self, kind: SpecKind, doc: Option<CommentGroupId>, keyword: Tk) -> SpecId {
        match kind {
            SpecKind::Import => self.parse_import_spec(doc),
            SpecKind::Value => self.parse_value_spec(doc, keyword),
            SpecKind::Type => self.parse_type_spec(doc),
        }
    }

    fn parse_import_spec(&mut self, doc: Option<CommentGroupId>) -> SpecId {
        let mut ident: Option<Ident> = None;
        match self.tok {
            Tk::Ident => {
                ident = Some(self.parse_ident());
            }
            Tk::Period => {
                let offset = (self.pos.0 - self.base) as usize;
                ident = Some(Ident {
                    name_pos: self.pos,
                    name: self.ast.source_text(offset, 1),
                });
                self.next();
            }
            _ => {}
        }

        let pos = self.pos;
        let mut path = Text::EMPTY;
        let mut end = NO_POS;
        if self.tok == Tk::String {
            path = self.lit_text();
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

        let spec = self.ast.push_spec(Spec::Import(ImportSpec {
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
        }));
        self.imports.push(spec);
        spec
    }

    fn parse_value_spec(&mut self, doc: Option<CommentGroupId>, keyword: Tk) -> SpecId {
        let names = self.parse_ident_list();
        let mut typ: Option<ExprId> = None;
        let mut values = List::EMPTY;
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
        self.ast.push_spec(Spec::Value(ValueSpec {
            doc,
            names,
            typ,
            values,
            comment,
        }))
    }

    /// `parseGenericType`: the type parameters, the `=` position, and the
    /// type.
    fn parse_generic_type(
        &mut self,
        open_pos: Pos,
        name0: Ident,
        typ0: Option<ExprId>,
    ) -> (FieldListId, Pos, ExprId) {
        let list = self.parse_parameter_list(Some(name0), typ0, Tk::Rbrack, false);
        let close_pos = self.expect(Tk::Rbrack);
        let type_params = self.ast.push_field_list(FieldList {
            opening: open_pos,
            list,
            closing: close_pos,
        });
        let mut assign = NO_POS;
        if self.tok == Tk::Assign {
            assign = self.pos;
            self.next();
        }
        (type_params, assign, self.parse_type())
    }

    fn parse_type_spec(&mut self, doc: Option<CommentGroupId>) -> SpecId {
        let name = self.parse_ident();
        let mut type_params = None;
        let mut assign = NO_POS;
        let typ;

        if self.tok == Tk::Lbrack {
            let lbrack = self.pos;
            self.next();
            if self.tok == Tk::Ident {
                let id = self.parse_ident();
                let mut x = self.ident_expr(id);
                if self.tok != Tk::Lbrack {
                    self.expr_lev += 1;
                    let lhs = self.parse_primary_expr(Some(x));
                    x = self.parse_binary_expr(Some(lhs), crate::token::LOWEST_PREC + 1);
                    self.expr_lev -= 1;
                }
                let force = self.tok == Tk::Comma;
                // `extract_name` never changes `x`, so it is still the
                // expression to fall back on.
                match self.extract_name(x, force) {
                    (Some(pname), ptype) if ptype.is_some() || self.tok != Tk::Rbrack => {
                        let (tp, a, t) = self.parse_generic_type(lbrack, pname, ptype);
                        type_params = Some(tp);
                        assign = a;
                        typ = t;
                    }
                    _ => {
                        typ = self.parse_array_type(lbrack, Some(x));
                    }
                }
            } else {
                typ = self.parse_array_type(lbrack, None);
            }
        } else {
            if self.tok == Tk::Assign {
                assign = self.pos;
                self.next();
            }
            typ = self.parse_type();
        }

        let comment = self.expect_semi();
        self.ast.push_spec(Spec::Type(TypeSpec {
            doc,
            name,
            type_params,
            assign,
            typ: Some(typ),
            comment,
        }))
    }

    fn parse_gen_decl(&mut self, keyword: Tk, kind: SpecKind) -> DeclId {
        let doc = self.lead_comment;
        let pos = self.expect(keyword);
        let mut lparen = NO_POS;
        let mut rparen = NO_POS;
        let mark = self.spec_stack.len();
        if self.tok == Tk::Lparen {
            lparen = self.pos;
            self.next();
            while self.tok != Tk::Rparen && self.tok != Tk::Eof {
                let d = self.lead_comment;
                let s = self.parse_spec(kind, d, keyword);
                self.spec_stack.push(s);
            }
            rparen = self.expect(Tk::Rparen);
            self.expect_semi();
        } else {
            let s = self.parse_spec(kind, None, keyword);
            self.spec_stack.push(s);
        }
        let specs = self.take_specs(mark);
        self.ast.push_decl(Decl::Gen(GenDecl {
            doc,
            tok_pos: pos,
            tok: keyword,
            lparen,
            specs,
            rparen,
        }))
    }

    fn parse_func_decl(&mut self) -> DeclId {
        let doc = self.lead_comment;
        let pos = self.expect(Tk::Func);

        let mut recv: Option<FieldListId> = None;
        if self.tok == Tk::Lparen {
            recv = self.parse_parameters(false);
        }

        let name = self.parse_ident();

        let mut tparams: Option<FieldListId> = None;
        if self.tok == Tk::Lbrack {
            tparams = self.parse_type_parameters();
            if let (Some(_), Some(tp)) = (recv, tparams) {
                let opening = self.ast.field_list(tp).opening;
                self.error(opening, "method must have no type parameters");
                tparams = None;
            }
        }
        let params = self.parse_parameters(false);
        let results = self.parse_parameters(true);

        let mut body: Option<BlockId> = None;
        match self.tok {
            Tk::Lbrace => {
                body = Some(self.parse_block_stmt());
                self.expect_semi();
            }
            Tk::Semicolon => {
                self.next();
                if self.tok == Tk::Lbrace {
                    self.error(self.pos, "unexpected semicolon or newline before {");
                    body = Some(self.parse_block_stmt());
                    self.expect_semi();
                }
            }
            _ => {
                self.expect_semi();
            }
        }

        self.ast.push_decl(Decl::Func(FuncDecl {
            doc,
            recv,
            name,
            typ: FuncType {
                func: pos,
                type_params: tparams,
                params,
                results,
            },
            body,
        }))
    }

    fn parse_decl(&mut self, sync: fn(Tk) -> bool) -> DeclId {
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
                self.ast.push_decl(Decl::Bad(BadDecl {
                    from: pos,
                    to: self.pos,
                }))
            }
        }
    }

    // ------------------------------------------------------------------
    // Source files.

    /// Fills in the file node. When the package clause does not parse, the
    /// file node keeps its empty defaults (no comments, no Go version), as
    /// goparser's does.
    fn parse_file(&mut self) {
        if self.errors.is_empty() && self.parse_file_body() {
            let groups = self.ast.comment_groups.len();
            self.ast.file.comments = self.ast.push_list((0..groups).map(CommentGroupId::new));
        } else {
            self.ast.comment_groups.clear();
            self.ast.comments.clear();
            self.ast.file.go_version.clear();
        }
    }

    /// Whether the package clause parsed.
    fn parse_file_body(&mut self) -> bool {
        let doc = self.lead_comment;
        let pos = self.expect(Tk::Package);
        let name = self.parse_ident();
        if self.ast.str(name.name) == "_" && self.mode.contains(Mode::DECLARATION_ERRORS) {
            self.error(self.pos, "invalid package name _");
        }
        self.expect_semi();

        if !self.errors.is_empty() {
            return false;
        }

        let mark = self.decl_stack.len();
        if !self.mode.contains(Mode::PACKAGE_CLAUSE_ONLY) {
            while self.tok == Tk::Import {
                let d = self.parse_gen_decl(Tk::Import, SpecKind::Import);
                self.decl_stack.push(d);
            }

            if !self.mode.contains(Mode::IMPORTS_ONLY) {
                let mut prev = Tk::Import;
                while self.tok != Tk::Eof {
                    if self.tok == Tk::Import && prev != Tk::Import {
                        self.error(self.pos, "imports must appear before other declarations");
                    }
                    prev = self.tok;
                    let d = self.parse_decl(tok_decl_start);
                    self.decl_stack.push(d);
                }
            }
        }

        let decls = self.ast.push_list(self.decl_stack.drain(mark..));
        let imports = self.ast.push_list(std::mem::take(&mut self.imports));
        self.ast.file.doc = doc;
        self.ast.file.package = pos;
        self.ast.file.name = name;
        self.ast.file.decls = decls;
        self.ast.file.imports = imports;
        true
    }
}
