//! The byte range of a [`syn`] expression, from its first and last tokens.
//!
//! Both halves of what `span().byte_range()` would cost are avoided here.
//! [`Spanned::span`](syn::spanned::Spanned) renders a node's whole token
//! stream to find its first and last token, so asking it of every expression
//! in a file costs each expression its whole subtree: quadratic in how deep
//! the expressions nest, and an allocation per token. [`expr_range`] reads the
//! two tokens off the tree instead, and agrees with `span()` exactly (see the
//! corpus test below): node ids are looked up by range, so an expression's
//! range must be the one its id was indexed under. The rare node it has no
//! rule for is asked of `span()`.
//!
//! And a span's byte offsets are read off a line table of the file
//! ([`Offsets`]) rather than [`Span::byte_range`], which converts the
//! character offsets `proc-macro2` keeps to byte offsets by counting
//! characters, through a cache it locks and grows on every call.

use std::collections::HashMap;

use proc_macro2::{LineColumn, Span};
use syn::spanned::Spanned;
use syn::{Expr, MacroDelimiter, Path, QSelf, RangeLimits, ReturnType, UnOp};

/// Where each line of a parsed file starts, so that a span's position — its
/// line and character column — is a byte offset at a lookup.
///
/// Of the text `syn` parsed, which is the file less a byte order mark and a
/// `#!` line ([`syn::parse_file`] strips both): what [`Span::byte_range`] is
/// relative to, and so what these offsets are too.
pub struct Offsets {
    /// The byte offset each line starts at.
    line_starts: Vec<u32>,
    /// For each line that is not all ASCII, the byte offset of each of its
    /// characters from where the line starts, and then of its end.
    wide: HashMap<u32, Vec<u32>>,
}

impl Offsets {
    /// The offsets of `text`, a file as it was given to [`syn::parse_file`],
    /// which parsed it as `file`.
    pub fn of(text: &str, file: &syn::File) -> Self {
        let bom = if text.starts_with('\u{feff}') { 3 } else { 0 };
        let shebang = file.shebang.as_ref().map_or(0, String::len);
        Self::new(&text[bom + shebang..])
    }

    fn new(parsed: &str) -> Self {
        let mut line_starts = vec![0];
        let mut wide = HashMap::new();
        let mut start = 0;
        for line in parsed.split_inclusive('\n') {
            if !line.is_ascii() {
                let mut chars: Vec<u32> = line.char_indices().map(|(at, _)| at as u32).collect();
                chars.push(line.len() as u32);
                wide.insert((line_starts.len() - 1) as u32, chars);
            }
            start += line.len();
            if line.ends_with('\n') {
                line_starts.push(start as u32);
            }
        }
        Self { line_starts, wide }
    }

    fn offset(&self, at: LineColumn) -> u32 {
        let line = at.line.saturating_sub(1);
        let start = self.line_starts.get(line).copied().unwrap_or(0);
        match self.wide.get(&(line as u32)) {
            None => start + at.column as u32,
            Some(chars) => {
                start
                    + chars
                        .get(at.column)
                        .copied()
                        .unwrap_or_else(|| *chars.last().unwrap_or(&0))
            }
        }
    }

    /// `span`'s byte range: what [`Span::byte_range`] gives.
    pub fn span(&self, span: Span) -> (u32, u32) {
        (self.offset(span.start()), self.offset(span.end()))
    }

    fn lo(&self, span: Span) -> u32 {
        self.offset(span.start())
    }

    fn hi(&self, span: Span) -> u32 {
        self.offset(span.end())
    }
}

impl Offsets {
    /// `expr`'s byte range: the start of its first token to the end of its last.
    pub fn expr_range(&self, expr: &Expr) -> (u32, u32) {
        (self.expr_lo(expr), self.expr_hi(expr))
    }

    /// A path expression's byte range: what [`expr_range`] gives the
    /// `Expr::Path` it is.
    pub fn expr_path_range(&self, p: &syn::ExprPath) -> (u32, u32) {
        let start = self
            .attrs_lo(&p.attrs)
            .unwrap_or_else(|| self.path_lo(p.qself.as_ref(), &p.path));
        (start, self.path_hi(&p.path))
    }

    /// A method call's byte range: what [`expr_range`] gives the
    /// `Expr::MethodCall` it is.
    pub fn method_call_range(&self, m: &syn::ExprMethodCall) -> (u32, u32) {
        let start = self
            .attrs_lo(&m.attrs)
            .unwrap_or_else(|| self.expr_lo(&m.receiver));
        (start, self.hi(m.paren_token.span.close()))
    }

    /// A call's byte range: what [`expr_range`] gives the `Expr::Call` it is.
    pub fn call_range(&self, c: &syn::ExprCall) -> (u32, u32) {
        let start = self
            .attrs_lo(&c.attrs)
            .unwrap_or_else(|| self.expr_lo(&c.func));
        (start, self.hi(c.paren_token.span.close()))
    }

    /// Where `node` starts, as `span()` has it: for what [`expr_range`] has no
    /// rule of its own for.
    fn spanned_lo(&self, node: &impl Spanned) -> u32 {
        self.lo(node.span())
    }

    fn spanned_hi(&self, node: &impl Spanned) -> u32 {
        self.hi(node.span())
    }

    fn attrs_lo(&self, attrs: &[syn::Attribute]) -> Option<u32> {
        attrs.first().map(|a| self.lo(a.pound_token.spans[0]))
    }

    fn label_lo(&self, label: &Option<syn::Label>) -> Option<u32> {
        label.as_ref().map(|l| self.lo(l.name.apostrophe))
    }

    fn path_lo(&self, qself: Option<&QSelf>, path: &Path) -> u32 {
        if let Some(q) = qself {
            return self.lo(q.lt_token.spans[0]);
        }
        if let Some(colon) = &path.leading_colon {
            return self.lo(colon.spans[0]);
        }
        match path.segments.first() {
            Some(seg) => self.lo(seg.ident.span()),
            None => self.spanned_lo(path),
        }
    }

    fn path_hi(&self, path: &Path) -> u32 {
        let Some(seg) = path.segments.last() else {
            return self.spanned_hi(path);
        };
        match &seg.arguments {
            syn::PathArguments::None => self.hi(seg.ident.span()),
            syn::PathArguments::AngleBracketed(args) => self.hi(args.gt_token.spans[0]),
            syn::PathArguments::Parenthesized(args) => match &args.output {
                ReturnType::Default => self.hi(args.paren_token.span.close()),
                ReturnType::Type(_, ty) => self.spanned_hi(ty),
            },
        }
    }

    fn delimiter_hi(&self, delimiter: &MacroDelimiter) -> u32 {
        match delimiter {
            MacroDelimiter::Paren(p) => self.hi(p.span.close()),
            MacroDelimiter::Brace(b) => self.hi(b.span.close()),
            MacroDelimiter::Bracket(b) => self.hi(b.span.close()),
        }
    }

    /// The outer attributes an expression starts with, if it has any.
    fn expr_attrs<'e>(&self, expr: &'e Expr) -> &'e [syn::Attribute] {
        match expr {
            Expr::Array(e) => &e.attrs,
            Expr::Assign(e) => &e.attrs,
            Expr::Async(e) => &e.attrs,
            Expr::Await(e) => &e.attrs,
            Expr::Binary(e) => &e.attrs,
            Expr::Block(e) => &e.attrs,
            Expr::Break(e) => &e.attrs,
            Expr::Call(e) => &e.attrs,
            Expr::Cast(e) => &e.attrs,
            Expr::Closure(e) => &e.attrs,
            Expr::Const(e) => &e.attrs,
            Expr::Continue(e) => &e.attrs,
            Expr::Field(e) => &e.attrs,
            Expr::ForLoop(e) => &e.attrs,
            Expr::Group(e) => &e.attrs,
            Expr::If(e) => &e.attrs,
            Expr::Index(e) => &e.attrs,
            Expr::Infer(e) => &e.attrs,
            Expr::Let(e) => &e.attrs,
            Expr::Lit(e) => &e.attrs,
            Expr::Loop(e) => &e.attrs,
            Expr::Macro(e) => &e.attrs,
            Expr::Match(e) => &e.attrs,
            Expr::MethodCall(e) => &e.attrs,
            Expr::Paren(e) => &e.attrs,
            Expr::Path(e) => &e.attrs,
            Expr::Range(e) => &e.attrs,
            Expr::RawAddr(e) => &e.attrs,
            Expr::Reference(e) => &e.attrs,
            Expr::Repeat(e) => &e.attrs,
            Expr::Return(e) => &e.attrs,
            Expr::Struct(e) => &e.attrs,
            Expr::Try(e) => &e.attrs,
            Expr::TryBlock(e) => &e.attrs,
            Expr::Tuple(e) => &e.attrs,
            Expr::Unary(e) => &e.attrs,
            Expr::Unsafe(e) => &e.attrs,
            Expr::While(e) => &e.attrs,
            Expr::Yield(e) => &e.attrs,
            _ => &[],
        }
    }

    fn expr_lo(&self, expr: &Expr) -> u32 {
        if let Some(at) = self.attrs_lo(self.expr_attrs(expr)) {
            return at;
        }
        match expr {
            Expr::Array(e) => self.lo(e.bracket_token.span.open()),
            Expr::Assign(e) => self.expr_lo(&e.left),
            Expr::Async(e) => self.lo(e.async_token.span),
            Expr::Await(e) => self.expr_lo(&e.base),
            Expr::Binary(e) => self.expr_lo(&e.left),
            Expr::Block(e) => self
                .label_lo(&e.label)
                .unwrap_or_else(|| self.lo(e.block.brace_token.span.open())),
            Expr::Break(e) => self.lo(e.break_token.span),
            Expr::Call(e) => self.expr_lo(&e.func),
            Expr::Cast(e) => self.expr_lo(&e.expr),
            Expr::Closure(e) => {
                if let Some(l) = &e.lifetimes {
                    self.lo(l.for_token.span)
                } else if let Some(t) = &e.constness {
                    self.lo(t.span)
                } else if let Some(t) = &e.movability {
                    self.lo(t.span)
                } else if let Some(t) = &e.asyncness {
                    self.lo(t.span)
                } else if let Some(t) = &e.capture {
                    self.lo(t.span)
                } else {
                    self.lo(e.or1_token.spans[0])
                }
            }
            Expr::Const(e) => self.lo(e.const_token.span),
            Expr::Continue(e) => self.lo(e.continue_token.span),
            Expr::Field(e) => self.expr_lo(&e.base),
            Expr::ForLoop(e) => self
                .label_lo(&e.label)
                .unwrap_or_else(|| self.lo(e.for_token.span)),
            Expr::If(e) => self.lo(e.if_token.span),
            Expr::Index(e) => self.expr_lo(&e.expr),
            Expr::Infer(e) => self.lo(e.underscore_token.spans[0]),
            Expr::Let(e) => self.lo(e.let_token.span),
            Expr::Lit(e) => self.lo(e.lit.span()),
            Expr::Loop(e) => self
                .label_lo(&e.label)
                .unwrap_or_else(|| self.lo(e.loop_token.span)),
            Expr::Macro(e) => self.path_lo(None, &e.mac.path),
            Expr::Match(e) => self.lo(e.match_token.span),
            Expr::MethodCall(e) => self.expr_lo(&e.receiver),
            Expr::Paren(e) => self.lo(e.paren_token.span.open()),
            Expr::Path(e) => self.path_lo(e.qself.as_ref(), &e.path),
            Expr::Range(e) => match &e.start {
                Some(start) => self.expr_lo(start),
                None => match &e.limits {
                    RangeLimits::HalfOpen(t) => self.lo(t.spans[0]),
                    RangeLimits::Closed(t) => self.lo(t.spans[0]),
                },
            },
            Expr::RawAddr(e) => self.lo(e.and_token.spans[0]),
            Expr::Reference(e) => self.lo(e.and_token.spans[0]),
            Expr::Repeat(e) => self.lo(e.bracket_token.span.open()),
            Expr::Return(e) => self.lo(e.return_token.span),
            Expr::Struct(e) => self.path_lo(e.qself.as_ref(), &e.path),
            Expr::Try(e) => self.expr_lo(&e.expr),
            Expr::TryBlock(e) => self.lo(e.try_token.span),
            Expr::Tuple(e) => self.lo(e.paren_token.span.open()),
            Expr::Unary(e) => match &e.op {
                UnOp::Deref(t) => self.lo(t.spans[0]),
                UnOp::Not(t) => self.lo(t.spans[0]),
                UnOp::Neg(t) => self.lo(t.spans[0]),
                _ => self.spanned_lo(expr),
            },
            Expr::Unsafe(e) => self.lo(e.unsafe_token.span),
            Expr::While(e) => self
                .label_lo(&e.label)
                .unwrap_or_else(|| self.lo(e.while_token.span)),
            Expr::Yield(e) => self.lo(e.yield_token.span),
            _ => self.spanned_lo(expr),
        }
    }

    fn expr_hi(&self, expr: &Expr) -> u32 {
        match expr {
            Expr::Array(e) => self.hi(e.bracket_token.span.close()),
            Expr::Assign(e) => self.expr_hi(&e.right),
            Expr::Async(e) => self.hi(e.block.brace_token.span.close()),
            Expr::Await(e) => self.hi(e.await_token.span),
            Expr::Binary(e) => self.expr_hi(&e.right),
            Expr::Block(e) => self.hi(e.block.brace_token.span.close()),
            Expr::Break(e) => match (&e.expr, &e.label) {
                (Some(value), _) => self.expr_hi(value),
                (None, Some(label)) => self.hi(label.ident.span()),
                (None, None) => self.hi(e.break_token.span),
            },
            Expr::Call(e) => self.hi(e.paren_token.span.close()),
            Expr::Cast(e) => self.spanned_hi(&e.ty),
            Expr::Closure(e) => self.expr_hi(&e.body),
            Expr::Const(e) => self.hi(e.block.brace_token.span.close()),
            Expr::Continue(e) => match &e.label {
                Some(label) => self.hi(label.ident.span()),
                None => self.hi(e.continue_token.span),
            },
            Expr::Field(e) => match &e.member {
                syn::Member::Named(ident) => self.hi(ident.span()),
                syn::Member::Unnamed(index) => self.hi(index.span),
            },
            Expr::ForLoop(e) => self.hi(e.body.brace_token.span.close()),
            Expr::If(e) => match &e.else_branch {
                Some((_, els)) => self.expr_hi(els),
                None => self.hi(e.then_branch.brace_token.span.close()),
            },
            Expr::Index(e) => self.hi(e.bracket_token.span.close()),
            Expr::Infer(e) => self.hi(e.underscore_token.spans[0]),
            Expr::Let(e) => self.expr_hi(&e.expr),
            Expr::Lit(e) => self.hi(e.lit.span()),
            Expr::Loop(e) => self.hi(e.body.brace_token.span.close()),
            Expr::Macro(e) => self.delimiter_hi(&e.mac.delimiter),
            Expr::Match(e) => self.hi(e.brace_token.span.close()),
            Expr::MethodCall(e) => self.hi(e.paren_token.span.close()),
            Expr::Paren(e) => self.hi(e.paren_token.span.close()),
            Expr::Path(e) => self.path_hi(&e.path),
            Expr::Range(e) => match &e.end {
                Some(end) => self.expr_hi(end),
                None => match &e.limits {
                    RangeLimits::HalfOpen(t) => self.hi(t.spans[1]),
                    RangeLimits::Closed(t) => self.hi(t.spans[2]),
                },
            },
            Expr::RawAddr(e) => self.expr_hi(&e.expr),
            Expr::Reference(e) => self.expr_hi(&e.expr),
            Expr::Repeat(e) => self.hi(e.bracket_token.span.close()),
            Expr::Return(e) => match &e.expr {
                Some(value) => self.expr_hi(value),
                None => self.hi(e.return_token.span),
            },
            Expr::Struct(e) => self.hi(e.brace_token.span.close()),
            Expr::Try(e) => self.hi(e.question_token.spans[0]),
            Expr::TryBlock(e) => self.hi(e.block.brace_token.span.close()),
            Expr::Tuple(e) => self.hi(e.paren_token.span.close()),
            Expr::Unary(e) => self.expr_hi(&e.expr),
            Expr::Unsafe(e) => self.hi(e.block.brace_token.span.close()),
            Expr::While(e) => self.hi(e.body.brace_token.span.close()),
            Expr::Yield(e) => match &e.expr {
                Some(value) => self.expr_hi(value),
                None => self.hi(e.yield_token.span),
            },
            _ => self.spanned_hi(expr),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use syn::visit::{self, Visit};

    use super::*;
    use crate::rs::parseutil::macro_body;

    /// Every expression, macro bodies' included, as `assign_ids` walks them.
    struct Check<'f> {
        file: &'f Path,
        offsets: Offsets,
        checked: usize,
    }

    impl<'ast> Visit<'ast> for Check<'_> {
        fn visit_expr(&mut self, e: &'ast Expr) {
            let span = e.span();
            let r = span.byte_range();
            let want = (r.start as u32, r.end as u32);
            assert_eq!(
                self.offsets.span(span),
                want,
                "{}: span offsets",
                self.file.display()
            );
            assert_eq!(
                self.offsets.expr_range(e),
                want,
                "{}: `{}`",
                self.file.display(),
                quote::ToTokens::to_token_stream(e)
            );
            self.checked += 1;
            visit::visit_expr(self, e);
        }
        fn visit_macro(&mut self, mac: &'ast syn::Macro) {
            for stmt in macro_body(mac) {
                self.visit_stmt(&stmt);
            }
        }
    }

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if name == "target" || name == "node_modules" || name == ".git" {
                continue;
            }
            match entry.file_type() {
                Ok(t) if t.is_dir() => rust_files(&path, out),
                Ok(t) if t.is_file() && path.extension().is_some_and(|e| e == "rs") => {
                    out.push(path)
                }
                _ => {}
            }
        }
    }

    /// Agrees with `span()` on every expression of a corpus: this crate's
    /// own sources, or the directories `RS_RANGE_CORPUS` lists (the whole
    /// workspace's `crates` agrees too; it only takes longer, `span()` being
    /// what is slow).
    #[test]
    fn agrees_with_span_on_a_corpus() {
        let roots: Vec<PathBuf> = match std::env::var("RS_RANGE_CORPUS") {
            Ok(dirs) => std::env::split_paths(&dirs).collect(),
            Err(_) => vec![Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()],
        };
        let mut files = Vec::new();
        for root in &roots {
            rust_files(root, &mut files);
        }
        let mut checked = 0;
        for file in &files {
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            let Ok(parsed) = syn::parse_file(&text) else {
                continue;
            };
            let mut check = Check {
                file,
                offsets: Offsets::of(&text, &parsed),
                checked: 0,
            };
            check.visit_file(&parsed);
            checked += check.checked;
        }
        assert!(checked > 10_000, "only {checked} expressions checked");
    }
}
