//! Body name resolution: what each identifier occurrence refers to.
//!
//! The one query that walks statements — and deliberately the *only* one, so
//! the crate's total body-walking cost is auditable here. It produces the
//! classification v2 called `identKind`: whether an identifier names a local,
//! a package-scope declaration, an imported package, or something else. That
//! classification is what tells `x.Foo()` (a value's method) apart from
//! `pkg.Foo()` (a qualified reference) — the distinction every reference
//! scanner above this crate needs.
//!
//! No firewall: this re-runs on every edit to its file (a body edit changes
//! body scopes, so there is nothing stable to hide behind), and its output
//! carries fresh ranges. It reads the always-fresh [`parse`], so the
//! stale-span footgun cannot arise. It backdates when the classification is
//! unchanged, sparing downstream reference scans.
//!
//! Two deliberate simplifications, both inherited from v2 with the same
//! rationale:
//!
//! - **A composite literal's bare-identifier keys are not classified**
//!   (`Point{X: 1}`): without type inference a struct-field key cannot be
//!   told from a map-key expression. Field keys are the common case, and
//!   treating one as a reference would fabricate a usage.
//! - **A selector's field is not an identifier occurrence** (`x.Foo` visits
//!   `x` only): what `Foo` means depends on what `x` is, which is the
//!   *caller's* question, answered through resolution — not a scope question.

use std::collections::HashSet;
use std::sync::Arc;

use encore_goparser::flat::{
    Ast, CallExpr, CaseClause, CommClause, Decl, Expr, ExprId, FieldListId, Ident, List, Spec,
    SpecId, Stmt, StmtId,
};
use encore_goparser::token::Token;

use crate::file::{GoFile, parse};
use crate::input::GoWorkspace;
use crate::items::Range;
use crate::names::{FileScope, file_scope, is_universe};
use crate::pkg::Package;

/// What an identifier occurrence refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::Update)]
pub enum IdentKind {
    /// A local: a parameter, receiver, result, or a name bound by `:=`,
    /// `var`, `const`, `type`, a range clause, or a type switch, in some
    /// enclosing scope.
    Local,
    /// A declaration at this package's scope.
    PkgScope,
    /// An imported package's local name.
    Import,
    /// A name contributed by a dot import.
    Dot,
    /// A predeclared (universe) name.
    Universe,
    /// Nothing in scope declares it (broken source, or a name this layer
    /// cannot see).
    Unresolved,
}

/// One identifier occurrence in a file, classified.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct IdentOccurrence {
    pub name: Arc<str>,
    pub kind: IdentKind,
    /// The identifier's range, file-local.
    pub range: Range,
}

/// Every identifier occurrence in the file, classified against its scopes.
/// Ordered by position.
#[salsa::tracked(returns(ref))]
pub fn body_names<'db>(
    db: &'db dyn salsa::Database,
    ws: GoWorkspace,
    pkg: Package<'db>,
    f: GoFile<'db>,
) -> Vec<IdentOccurrence> {
    let Some(file) = parse(db, f).file else {
        return Vec::new();
    };
    let scope = file_scope(db, ws, pkg, f);
    let mut walker = Walker {
        ast: &file,
        file_scope: scope,
        locals: Vec::new(),
        out: Vec::new(),
    };
    walker.file();
    walker.out
}

struct Walker<'a, 'db> {
    ast: &'a Ast,
    file_scope: &'a FileScope<'db>,
    /// The stack of local scopes, innermost last.
    locals: Vec<HashSet<Arc<str>>>,
    out: Vec<IdentOccurrence>,
}

impl Walker<'_, '_> {
    // -- scope machinery ---------------------------------------------------

    fn push(&mut self) {
        self.locals.push(HashSet::new());
    }

    fn pop(&mut self) {
        self.locals.pop();
    }

    /// Declares a name in the innermost scope. `_` declares nothing.
    fn declare(&mut self, name: &str) {
        if name == "_" {
            return;
        }
        if let Some(scope) = self.locals.last_mut() {
            scope.insert(Arc::from(name));
        }
    }

    fn classify(&self, name: &str) -> IdentKind {
        if self.locals.iter().rev().any(|s| s.contains(name)) {
            return IdentKind::Local;
        }
        if self.file_scope.pkg_scope.contains_key(name) {
            return IdentKind::PkgScope;
        }
        if self.file_scope.imports.contains_key(name) {
            return IdentKind::Import;
        }
        if self.file_scope.dot.contains_key(name) {
            return IdentKind::Dot;
        }
        if is_universe(name) {
            return IdentKind::Universe;
        }
        IdentKind::Unresolved
    }

    fn emit(&mut self, ident: Ident) {
        let name = self.ast.str(ident.name);
        if name == "_" {
            return;
        }
        let kind = self.classify(name);
        let start = (ident.name_pos.0 - 1).max(0) as u32;
        self.out.push(IdentOccurrence {
            name: Arc::from(name),
            kind,
            range: Range::new(start, start + name.len() as u32),
        });
    }

    /// Emits a definition site: the name is declared *and* recorded as a
    /// local occurrence.
    fn emit_def(&mut self, ident: Ident) {
        self.declare(self.ast.str(ident.name));
        self.emit(ident);
    }

    // -- declarations --------------------------------------------------------

    fn file(&mut self) {
        let ast = self.ast;
        for &decl in ast.list(ast.file.decls) {
            match ast.decl(decl) {
                Decl::Func(f) => {
                    self.push();
                    // Signature types first, then the names they bind — a
                    // parameter is not in scope in its own type.
                    if let Some(recv) = f.recv {
                        self.field_types(recv);
                    }
                    if let Some(tp) = f.typ.type_params {
                        self.declare_field_names(tp);
                        self.field_types(tp);
                    }
                    if let Some(params) = f.typ.params {
                        self.field_types(params);
                    }
                    if let Some(results) = f.typ.results {
                        self.field_types(results);
                    }
                    if let Some(recv) = f.recv {
                        self.declare_field_names(recv);
                    }
                    if let Some(params) = f.typ.params {
                        self.declare_field_names(params);
                    }
                    if let Some(results) = f.typ.results {
                        self.declare_field_names(results);
                    }
                    if let Some(body) = f.body {
                        self.stmts(ast.block(body).list);
                    }
                    self.pop();
                }
                Decl::Gen(g) => self.gen_specs(g.specs, /* declare_locals */ false),
                Decl::Bad(_) => {}
            }
        }
    }

    /// Walks a `var`/`const`/`type` declaration's specs. Inside a body the
    /// declared names join the innermost scope; at package scope they are
    /// already in the package scope and declaring them locally would shadow
    /// nothing.
    fn gen_specs(&mut self, specs: List<SpecId>, declare_locals: bool) {
        let ast = self.ast;
        for &spec in ast.list(specs) {
            match ast.spec(spec) {
                Spec::Value(v) => {
                    if let Some(ty) = v.typ {
                        self.expr(ty);
                    }
                    self.exprs(v.values);
                    for &name in ast.list(v.names) {
                        if declare_locals {
                            self.emit_def(name);
                        }
                    }
                }
                Spec::Type(t) => {
                    if declare_locals {
                        self.emit_def(t.name);
                    }
                    self.push();
                    if let Some(tp) = t.type_params {
                        self.declare_field_names(tp);
                        self.field_types(tp);
                    }
                    if let Some(ty) = t.typ {
                        self.expr(ty);
                    }
                    self.pop();
                }
                Spec::Import(_) => {}
            }
        }
    }

    /// Walks the *types* of a field list (parameters, results, receivers,
    /// type parameters), without declaring the names.
    fn field_types(&mut self, list: FieldListId) {
        let ast = self.ast;
        for &field in ast.list(ast.field_list(list).list) {
            if let Some(ty) = ast.field(field).typ {
                self.expr(ty);
            }
        }
    }

    /// Declares the *names* of a field list in the innermost scope, emitting
    /// each as a definition occurrence — a parameter's declaration is as much
    /// an occurrence as a `:=` binding's.
    fn declare_field_names(&mut self, list: FieldListId) {
        let ast = self.ast;
        for &field in ast.list(ast.field_list(list).list) {
            for &name in ast.list(ast.field(field).names) {
                self.emit_def(name);
            }
        }
    }

    // -- statements ----------------------------------------------------------

    fn stmts(&mut self, list: List<StmtId>) {
        for &stmt in self.ast.list(list) {
            self.stmt(stmt);
        }
    }

    fn exprs(&mut self, list: List<ExprId>) {
        for &expr in self.ast.list(list) {
            self.expr(expr);
        }
    }

    fn stmt(&mut self, stmt: StmtId) {
        let ast = self.ast;
        match ast.stmt(stmt) {
            Stmt::Decl(d) => match ast.decl(d.decl) {
                Decl::Gen(g) => self.gen_specs(g.specs, /* declare_locals */ true),
                Decl::Func(_) | Decl::Bad(_) => {}
            },
            Stmt::Labeled(l) => self.stmt(l.stmt),
            Stmt::Expr(e) => self.expr(e.x),
            Stmt::Send(s) => {
                self.expr(s.chan);
                self.expr(s.value);
            }
            Stmt::IncDec(s) => self.expr(s.x),
            Stmt::Assign(a) => {
                // Right side first: in `x := f(x)`, the argument is the
                // *outer* x.
                self.exprs(a.rhs);
                if a.tok == Token::Define {
                    for &lhs in ast.list(a.lhs) {
                        match ast.expr(lhs) {
                            Expr::Ident(id) => self.emit_def(*id),
                            _ => self.expr(lhs),
                        }
                    }
                } else {
                    self.exprs(a.lhs);
                }
            }
            Stmt::Go(g) => self.expr(g.call),
            Stmt::Defer(d) => self.expr(d.call),
            Stmt::Return(r) => self.exprs(r.results),
            Stmt::Branch(_) => {}
            Stmt::Block(b) => {
                self.push();
                self.stmts(ast.block(*b).list);
                self.pop();
            }
            Stmt::If(i) => {
                self.push();
                if let Some(init) = i.init {
                    self.stmt(init);
                }
                self.expr(i.cond);
                self.push();
                self.stmts(ast.block(i.body).list);
                self.pop();
                if let Some(els) = i.els {
                    self.stmt(els);
                }
                self.pop();
            }
            Stmt::Switch(s) => {
                self.push();
                if let Some(init) = s.init {
                    self.stmt(init);
                }
                if let Some(tag) = s.tag {
                    self.expr(tag);
                }
                self.stmts(ast.block(s.body).list);
                self.pop();
            }
            Stmt::TypeSwitch(s) => {
                self.push();
                if let Some(init) = s.init {
                    self.stmt(init);
                }
                // `x := y.(type)` — Go scopes `x` per clause; one scope for
                // the whole switch loses nothing without type inference.
                self.stmt(s.assign);
                self.stmts(ast.block(s.body).list);
                self.pop();
            }
            Stmt::CaseClause(c) => self.case_clause(c),
            Stmt::Select(s) => self.stmts(ast.block(s.body).list),
            Stmt::CommClause(c) => self.comm_clause(c),
            Stmt::For(f) => {
                self.push();
                if let Some(init) = f.init {
                    self.stmt(init);
                }
                if let Some(cond) = f.cond {
                    self.expr(cond);
                }
                if let Some(post) = f.post {
                    self.stmt(post);
                }
                self.push();
                self.stmts(ast.block(f.body).list);
                self.pop();
                self.pop();
            }
            Stmt::Range(r) => {
                self.push();
                self.expr(r.x);
                if r.tok == Token::Define {
                    for bound in [r.key, r.value].into_iter().flatten() {
                        match ast.expr(bound) {
                            Expr::Ident(id) => self.emit_def(*id),
                            _ => self.expr(bound),
                        }
                    }
                } else {
                    for bound in [r.key, r.value].into_iter().flatten() {
                        self.expr(bound);
                    }
                }
                self.stmts(ast.block(r.body).list);
                self.pop();
            }
            Stmt::Empty(_) | Stmt::Bad(_) => {}
        }
    }

    fn case_clause(&mut self, clause: &CaseClause) {
        self.push();
        self.exprs(clause.list);
        self.stmts(clause.body);
        self.pop();
    }

    fn comm_clause(&mut self, clause: &CommClause) {
        self.push();
        if let Some(comm) = clause.comm {
            self.stmt(comm);
        }
        self.stmts(clause.body);
        self.pop();
    }

    // -- expressions ---------------------------------------------------------

    fn call(&mut self, call: &CallExpr) {
        self.expr(call.fun);
        self.exprs(call.args);
    }

    fn expr(&mut self, expr: ExprId) {
        let ast = self.ast;
        match ast.expr(expr) {
            Expr::Ident(id) => self.emit(*id),
            // `x.Foo`: only `x` is an identifier occurrence. What `Foo`
            // means depends on what `x` is — the caller's question.
            Expr::Selector(sel) => self.expr(sel.x),
            Expr::BasicLit(_) => {}
            Expr::FuncLit(f) => {
                self.push();
                if let Some(tp) = f.typ.type_params {
                    self.declare_field_names(tp);
                    self.field_types(tp);
                }
                if let Some(params) = f.typ.params {
                    self.field_types(params);
                }
                if let Some(results) = f.typ.results {
                    self.field_types(results);
                }
                if let Some(params) = f.typ.params {
                    self.declare_field_names(params);
                }
                if let Some(results) = f.typ.results {
                    self.declare_field_names(results);
                }
                self.stmts(ast.block(f.body).list);
                self.pop();
            }
            Expr::CompositeLit(lit) => {
                if let Some(ty) = lit.typ {
                    self.expr(ty);
                }
                for &elt in ast.list(lit.elts) {
                    match ast.expr(elt) {
                        Expr::KeyValue(kv) => {
                            // A bare-identifier key is (almost always) a
                            // struct field name, not a reference. See the
                            // module docs.
                            if !matches!(ast.expr(kv.key), Expr::Ident(_)) {
                                self.expr(kv.key);
                            }
                            self.expr(kv.value);
                        }
                        _ => self.expr(elt),
                    }
                }
            }
            Expr::Paren(p) => self.expr(p.x),
            Expr::Index(i) => {
                self.expr(i.x);
                self.expr(i.index);
            }
            Expr::IndexList(i) => {
                self.expr(i.x);
                self.exprs(i.indices);
            }
            Expr::Slice(s) => {
                self.expr(s.x);
                for part in [s.low, s.high, s.max].into_iter().flatten() {
                    self.expr(part);
                }
            }
            Expr::TypeAssert(t) => {
                self.expr(t.x);
                if let Some(ty) = t.typ {
                    self.expr(ty);
                }
            }
            Expr::Call(c) => self.call(c),
            Expr::Star(s) => self.expr(s.x),
            Expr::Unary(u) => self.expr(u.x),
            Expr::Binary(b) => {
                self.expr(b.x);
                self.expr(b.y);
            }
            Expr::KeyValue(kv) => {
                self.expr(kv.key);
                self.expr(kv.value);
            }
            Expr::Ellipsis(e) => {
                if let Some(elt) = e.elt {
                    self.expr(elt);
                }
            }
            // Type expressions in expression position: the identifiers
            // inside classify normally; struct/interface member *names* are
            // not references.
            Expr::Array(a) => {
                if let Some(len) = a.len {
                    self.expr(len);
                }
                self.expr(a.elt);
            }
            Expr::Struct(s) => self.field_types(s.fields),
            Expr::Func(f) => {
                if let Some(params) = f.params {
                    self.field_types(params);
                }
                if let Some(results) = f.results {
                    self.field_types(results);
                }
            }
            Expr::Interface(i) => self.field_types(i.methods),
            Expr::Map(m) => {
                self.expr(m.key);
                self.expr(m.value);
            }
            Expr::Chan(c) => self.expr(c.value),
            Expr::Bad(_) => {}
        }
    }
}
