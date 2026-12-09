//! A path-aware pre-order walk over a flat [`Ast`], and structural equality
//! that ignores positions: the flat tree's [`crate::visit`].
//!
//! The walk visits exactly the nodes `goast`'s derived walk does, in the
//! same order and through the same [`Edge`]s (named after the `goast`
//! fields), so a pre-order index over it is the same index. That includes
//! its one quirk: the file's import specs are visited twice, once in their
//! declaration and once more through [`File::imports`], after the
//! declarations.

use super::*;
pub use crate::visit::{Edge, VisitControl};

/// A `Copy` handle to any visited node: the node, and its id when it has one.
/// Identifiers, literals and function types also appear inside other nodes
/// (a selector's name, an import's path, a function declaration's type), so
/// they are handed over by value or reference instead.
#[derive(Clone, Copy, Debug)]
pub enum NodeRef<'a> {
    BadExpr(ExprId, &'a BadExpr),
    Ident(Ident),
    Ellipsis(ExprId, &'a Ellipsis),
    BasicLit(BasicLit),
    FuncLit(ExprId, &'a FuncLit),
    CompositeLit(ExprId, &'a CompositeLit),
    ParenExpr(ExprId, &'a ParenExpr),
    SelectorExpr(ExprId, &'a SelectorExpr),
    IndexExpr(ExprId, &'a IndexExpr),
    IndexListExpr(ExprId, &'a IndexListExpr),
    SliceExpr(ExprId, &'a SliceExpr),
    TypeAssertExpr(ExprId, &'a TypeAssertExpr),
    CallExpr(ExprId, &'a CallExpr),
    StarExpr(ExprId, &'a StarExpr),
    UnaryExpr(ExprId, &'a UnaryExpr),
    BinaryExpr(ExprId, &'a BinaryExpr),
    KeyValueExpr(ExprId, &'a KeyValueExpr),
    ArrayType(ExprId, &'a ArrayType),
    StructType(ExprId, &'a StructType),
    FuncType(&'a FuncType),
    InterfaceType(ExprId, &'a InterfaceType),
    MapType(ExprId, &'a MapType),
    ChanType(ExprId, &'a ChanType),
    BadStmt(StmtId, &'a BadStmt),
    DeclStmt(StmtId, &'a DeclStmt),
    EmptyStmt(StmtId, &'a EmptyStmt),
    LabeledStmt(StmtId, &'a LabeledStmt),
    ExprStmt(StmtId, &'a ExprStmt),
    SendStmt(StmtId, &'a SendStmt),
    IncDecStmt(StmtId, &'a IncDecStmt),
    AssignStmt(StmtId, &'a AssignStmt),
    GoStmt(StmtId, &'a GoStmt),
    DeferStmt(StmtId, &'a DeferStmt),
    ReturnStmt(StmtId, &'a ReturnStmt),
    BranchStmt(StmtId, &'a BranchStmt),
    BlockStmt(BlockId, &'a BlockStmt),
    IfStmt(StmtId, &'a IfStmt),
    CaseClause(StmtId, &'a CaseClause),
    SwitchStmt(StmtId, &'a SwitchStmt),
    TypeSwitchStmt(StmtId, &'a TypeSwitchStmt),
    CommClause(StmtId, &'a CommClause),
    SelectStmt(StmtId, &'a SelectStmt),
    ForStmt(StmtId, &'a ForStmt),
    RangeStmt(StmtId, &'a RangeStmt),
    BadDecl(DeclId, &'a BadDecl),
    GenDecl(DeclId, &'a GenDecl),
    FuncDecl(DeclId, &'a FuncDecl),
    ImportSpec(SpecId, &'a ImportSpec),
    ValueSpec(SpecId, &'a ValueSpec),
    TypeSpec(SpecId, &'a TypeSpec),
    Field(FieldId, &'a Field),
    FieldList(FieldListId, &'a FieldList),
    GoFile(&'a File),
}

impl NodeRef<'_> {
    /// The node's start position (go/ast's `Pos`).
    pub fn pos(self, ast: &Ast) -> Pos {
        use NodeRef as N;
        match self {
            N::Ident(i) => i.name_pos,
            N::BasicLit(l) => l.value_pos,
            N::FuncType(t) => ast.func_type_pos(t),
            N::BadExpr(id, _)
            | N::Ellipsis(id, _)
            | N::FuncLit(id, _)
            | N::CompositeLit(id, _)
            | N::ParenExpr(id, _)
            | N::SelectorExpr(id, _)
            | N::IndexExpr(id, _)
            | N::IndexListExpr(id, _)
            | N::SliceExpr(id, _)
            | N::TypeAssertExpr(id, _)
            | N::CallExpr(id, _)
            | N::StarExpr(id, _)
            | N::UnaryExpr(id, _)
            | N::BinaryExpr(id, _)
            | N::KeyValueExpr(id, _)
            | N::ArrayType(id, _)
            | N::StructType(id, _)
            | N::InterfaceType(id, _)
            | N::MapType(id, _)
            | N::ChanType(id, _) => ast.expr_pos(id),
            N::BadStmt(id, _)
            | N::DeclStmt(id, _)
            | N::EmptyStmt(id, _)
            | N::LabeledStmt(id, _)
            | N::ExprStmt(id, _)
            | N::SendStmt(id, _)
            | N::IncDecStmt(id, _)
            | N::AssignStmt(id, _)
            | N::GoStmt(id, _)
            | N::DeferStmt(id, _)
            | N::ReturnStmt(id, _)
            | N::BranchStmt(id, _)
            | N::IfStmt(id, _)
            | N::CaseClause(id, _)
            | N::SwitchStmt(id, _)
            | N::TypeSwitchStmt(id, _)
            | N::CommClause(id, _)
            | N::SelectStmt(id, _)
            | N::ForStmt(id, _)
            | N::RangeStmt(id, _) => ast.stmt_pos(id),
            N::BlockStmt(_, b) => b.lbrace,
            N::BadDecl(id, _) | N::GenDecl(id, _) | N::FuncDecl(id, _) => ast.decl_pos(id),
            N::ImportSpec(id, _) | N::ValueSpec(id, _) | N::TypeSpec(id, _) => ast.spec_pos(id),
            N::Field(id, _) => ast.field_pos(id),
            N::FieldList(id, _) => ast.field_list_pos(id),
            N::GoFile(f) => f.package,
        }
    }

    /// The node's end position (go/ast's `End`).
    pub fn end(self, ast: &Ast) -> Pos {
        use NodeRef as N;
        match self {
            N::Ident(i) => ast.ident_end(i),
            N::BasicLit(l) => ast.basic_lit_end(l),
            N::FuncType(t) => ast.func_type_end(t),
            N::BadExpr(id, _)
            | N::Ellipsis(id, _)
            | N::FuncLit(id, _)
            | N::CompositeLit(id, _)
            | N::ParenExpr(id, _)
            | N::SelectorExpr(id, _)
            | N::IndexExpr(id, _)
            | N::IndexListExpr(id, _)
            | N::SliceExpr(id, _)
            | N::TypeAssertExpr(id, _)
            | N::CallExpr(id, _)
            | N::StarExpr(id, _)
            | N::UnaryExpr(id, _)
            | N::BinaryExpr(id, _)
            | N::KeyValueExpr(id, _)
            | N::ArrayType(id, _)
            | N::StructType(id, _)
            | N::InterfaceType(id, _)
            | N::MapType(id, _)
            | N::ChanType(id, _) => ast.expr_end(id),
            N::BadStmt(id, _)
            | N::DeclStmt(id, _)
            | N::EmptyStmt(id, _)
            | N::LabeledStmt(id, _)
            | N::ExprStmt(id, _)
            | N::SendStmt(id, _)
            | N::IncDecStmt(id, _)
            | N::AssignStmt(id, _)
            | N::GoStmt(id, _)
            | N::DeferStmt(id, _)
            | N::ReturnStmt(id, _)
            | N::BranchStmt(id, _)
            | N::IfStmt(id, _)
            | N::CaseClause(id, _)
            | N::SwitchStmt(id, _)
            | N::TypeSwitchStmt(id, _)
            | N::CommClause(id, _)
            | N::SelectStmt(id, _)
            | N::ForStmt(id, _)
            | N::RangeStmt(id, _) => ast.stmt_end(id),
            N::BlockStmt(id, _) => ast.block_end(id),
            N::BadDecl(id, _) | N::GenDecl(id, _) | N::FuncDecl(id, _) => ast.decl_end(id),
            N::ImportSpec(id, _) | N::ValueSpec(id, _) | N::TypeSpec(id, _) => ast.spec_end(id),
            N::Field(id, _) => ast.field_end(id),
            N::FieldList(id, _) => ast.field_list_end(id),
            N::GoFile(f) => match ast.list(f.decls).last() {
                Some(&last) => ast.decl_end(last),
                None => ast.ident_end(f.name),
            },
        }
    }

    /// The expression this node is, when it is one: identifiers and literals
    /// are handed over without their id, so this answers `None` for them.
    pub fn expr_id(self) -> Option<ExprId> {
        use NodeRef as N;
        match self {
            N::BadExpr(id, _)
            | N::Ellipsis(id, _)
            | N::FuncLit(id, _)
            | N::CompositeLit(id, _)
            | N::ParenExpr(id, _)
            | N::SelectorExpr(id, _)
            | N::IndexExpr(id, _)
            | N::IndexListExpr(id, _)
            | N::SliceExpr(id, _)
            | N::TypeAssertExpr(id, _)
            | N::CallExpr(id, _)
            | N::StarExpr(id, _)
            | N::UnaryExpr(id, _)
            | N::BinaryExpr(id, _)
            | N::KeyValueExpr(id, _)
            | N::ArrayType(id, _)
            | N::StructType(id, _)
            | N::InterfaceType(id, _)
            | N::MapType(id, _)
            | N::ChanType(id, _) => Some(id),
            _ => None,
        }
    }
}

/// One ancestor of the visited node: the ancestor and the [`Edge`] leading
/// from it toward the visited node.
#[derive(Clone, Copy, Debug)]
pub struct Frame<'a> {
    pub node: NodeRef<'a>,
    pub edge: Edge,
}

/// The visited node's ancestors, outermost first.
#[derive(Default)]
pub struct AstNodePath<'a> {
    frames: Vec<Frame<'a>>,
}

impl<'a> AstNodePath<'a> {
    /// The immediate parent frame, if any.
    pub fn parent(&self) -> Option<Frame<'a>> {
        self.frames.last().copied()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// The frames, outermost first.
    pub fn iter(&self) -> impl DoubleEndedIterator<Item = Frame<'a>> + '_ {
        self.frames.iter().copied()
    }
}

/// A pre-order visitor: [`visit`](Visit::visit) is called for every node,
/// with its ancestors in `path`.
pub trait Visit<'a> {
    fn visit(&mut self, node: NodeRef<'a>, path: &AstNodePath<'a>) -> VisitControl;
}

/// Walks the whole tree in pre-order.
pub fn inspect_with_path<'a, V: Visit<'a>>(ast: &'a Ast, v: &mut V) {
    let mut w = Walker {
        ast,
        v,
        path: AstNodePath::default(),
    };
    w.file();
}

struct Walker<'a, 'v, V> {
    ast: &'a Ast,
    v: &'v mut V,
    path: AstNodePath<'a>,
}

impl<'a, V: Visit<'a>> Walker<'a, '_, V> {
    /// Visits `node`: whether to walk its children.
    fn enter(&mut self, node: NodeRef<'a>) -> bool {
        matches!(self.v.visit(node, &self.path), VisitControl::Continue)
    }

    fn down(&mut self, node: NodeRef<'a>, edge: Edge, f: impl FnOnce(&mut Self)) {
        self.path.frames.push(Frame { node, edge });
        f(self);
        self.path.frames.pop();
    }

    fn field(&mut self, node: NodeRef<'a>, field: &'static str, f: impl FnOnce(&mut Self)) {
        self.down(node, Edge::Field(field), f);
    }

    fn expr_at(&mut self, node: NodeRef<'a>, field: &'static str, e: ExprId) {
        self.field(node, field, |w| w.expr(e));
    }

    fn expr_opt(&mut self, node: NodeRef<'a>, field: &'static str, e: Option<ExprId>) {
        if let Some(e) = e {
            self.expr_at(node, field, e);
        }
    }

    fn exprs(&mut self, node: NodeRef<'a>, field: &'static str, list: List<ExprId>) {
        for (i, &e) in self.ast.list(list).iter().enumerate() {
            self.down(node, Edge::Index(field, i), |w| w.expr(e));
        }
    }

    fn stmts(&mut self, node: NodeRef<'a>, field: &'static str, list: List<StmtId>) {
        for (i, &s) in self.ast.list(list).iter().enumerate() {
            self.down(node, Edge::Index(field, i), |w| w.stmt(s));
        }
    }

    fn stmt_opt(&mut self, node: NodeRef<'a>, field: &'static str, s: Option<StmtId>) {
        if let Some(s) = s {
            self.field(node, field, |w| w.stmt(s));
        }
    }

    fn idents(&mut self, node: NodeRef<'a>, field: &'static str, list: List<Ident>) {
        for (i, &id) in self.ast.list(list).iter().enumerate() {
            self.down(node, Edge::Index(field, i), |w| {
                w.enter(NodeRef::Ident(id));
            });
        }
    }

    fn ident_at(&mut self, node: NodeRef<'a>, field: &'static str, id: Ident) {
        self.field(node, field, |w| {
            w.enter(NodeRef::Ident(id));
        });
    }

    fn basic_lit_at(&mut self, node: NodeRef<'a>, field: &'static str, lit: BasicLit) {
        self.field(node, field, |w| {
            w.enter(NodeRef::BasicLit(lit));
        });
    }

    fn field_list_opt(&mut self, node: NodeRef<'a>, field: &'static str, f: Option<FieldListId>) {
        if let Some(f) = f {
            self.field(node, field, |w| w.field_list(f));
        }
    }

    fn block_at(&mut self, node: NodeRef<'a>, field: &'static str, b: BlockId) {
        self.field(node, field, |w| w.block(b));
    }

    fn func_type(&mut self, t: &'a FuncType) {
        let node = NodeRef::FuncType(t);
        if self.enter(node) {
            self.field_list_opt(node, "type_params", t.type_params);
            self.field_list_opt(node, "params", t.params);
            self.field_list_opt(node, "results", t.results);
        }
    }

    fn field_list(&mut self, id: FieldListId) {
        let fl = self.ast.field_list(id);
        let node = NodeRef::FieldList(id, fl);
        if self.enter(node) {
            for (i, &f) in self.ast.list(fl.list).iter().enumerate() {
                self.down(node, Edge::Index("list", i), |w| w.field_node(f));
            }
        }
    }

    fn field_node(&mut self, id: FieldId) {
        let f = self.ast.field(id);
        let node = NodeRef::Field(id, f);
        if self.enter(node) {
            self.idents(node, "names", f.names);
            self.expr_opt(node, "typ", f.typ);
            if let Some(tag) = f.tag {
                self.basic_lit_at(node, "tag", tag);
            }
        }
    }

    fn block(&mut self, id: BlockId) {
        let b = self.ast.block(id);
        let node = NodeRef::BlockStmt(id, b);
        if self.enter(node) {
            self.stmts(node, "list", b.list);
        }
    }

    fn expr(&mut self, id: ExprId) {
        let ast = self.ast;
        use NodeRef as N;
        match ast.expr(id) {
            Expr::Bad(e) => {
                self.enter(N::BadExpr(id, e));
            }
            Expr::Ident(i) => {
                self.enter(N::Ident(*i));
            }
            Expr::Ellipsis(e) => {
                let node = N::Ellipsis(id, e);
                if self.enter(node) {
                    self.expr_opt(node, "elt", e.elt);
                }
            }
            Expr::BasicLit(l) => {
                self.enter(N::BasicLit(*l));
            }
            Expr::FuncLit(e) => {
                let node = N::FuncLit(id, e);
                if self.enter(node) {
                    self.field(node, "typ", |w| w.func_type(&e.typ));
                    self.block_at(node, "body", e.body);
                }
            }
            Expr::CompositeLit(e) => {
                let node = N::CompositeLit(id, e);
                if self.enter(node) {
                    self.expr_opt(node, "typ", e.typ);
                    self.exprs(node, "elts", e.elts);
                }
            }
            Expr::Paren(e) => {
                let node = N::ParenExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "x", e.x);
                }
            }
            Expr::Selector(e) => {
                let node = N::SelectorExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "x", e.x);
                    self.ident_at(node, "sel", e.sel);
                }
            }
            Expr::Index(e) => {
                let node = N::IndexExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "x", e.x);
                    self.expr_at(node, "index", e.index);
                }
            }
            Expr::IndexList(e) => {
                let node = N::IndexListExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "x", e.x);
                    self.exprs(node, "indices", e.indices);
                }
            }
            Expr::Slice(e) => {
                let node = N::SliceExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "x", e.x);
                    self.expr_opt(node, "low", e.low);
                    self.expr_opt(node, "high", e.high);
                    self.expr_opt(node, "max", e.max);
                }
            }
            Expr::TypeAssert(e) => {
                let node = N::TypeAssertExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "x", e.x);
                    self.expr_opt(node, "typ", e.typ);
                }
            }
            Expr::Call(e) => {
                let node = N::CallExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "fun", e.fun);
                    self.exprs(node, "args", e.args);
                }
            }
            Expr::Star(e) => {
                let node = N::StarExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "x", e.x);
                }
            }
            Expr::Unary(e) => {
                let node = N::UnaryExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "x", e.x);
                }
            }
            Expr::Binary(e) => {
                let node = N::BinaryExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "x", e.x);
                    self.expr_at(node, "y", e.y);
                }
            }
            Expr::KeyValue(e) => {
                let node = N::KeyValueExpr(id, e);
                if self.enter(node) {
                    self.expr_at(node, "key", e.key);
                    self.expr_at(node, "value", e.value);
                }
            }
            Expr::Array(e) => {
                let node = N::ArrayType(id, e);
                if self.enter(node) {
                    self.expr_opt(node, "len", e.len);
                    self.expr_at(node, "elt", e.elt);
                }
            }
            Expr::Struct(e) => {
                let node = N::StructType(id, e);
                if self.enter(node) {
                    self.field(node, "fields", |w| w.field_list(e.fields));
                }
            }
            Expr::Func(t) => self.func_type(t),
            Expr::Interface(e) => {
                let node = N::InterfaceType(id, e);
                if self.enter(node) {
                    self.field(node, "methods", |w| w.field_list(e.methods));
                }
            }
            Expr::Map(e) => {
                let node = N::MapType(id, e);
                if self.enter(node) {
                    self.expr_at(node, "key", e.key);
                    self.expr_at(node, "value", e.value);
                }
            }
            Expr::Chan(e) => {
                let node = N::ChanType(id, e);
                if self.enter(node) {
                    self.expr_at(node, "value", e.value);
                }
            }
        }
    }

    fn stmt(&mut self, id: StmtId) {
        let ast = self.ast;
        use NodeRef as N;
        match ast.stmt(id) {
            Stmt::Bad(s) => {
                self.enter(N::BadStmt(id, s));
            }
            Stmt::Decl(s) => {
                let node = N::DeclStmt(id, s);
                if self.enter(node) {
                    self.field(node, "decl", |w| w.decl(s.decl));
                }
            }
            Stmt::Empty(s) => {
                self.enter(N::EmptyStmt(id, s));
            }
            Stmt::Labeled(s) => {
                let node = N::LabeledStmt(id, s);
                if self.enter(node) {
                    self.ident_at(node, "label", s.label);
                    self.field(node, "stmt", |w| w.stmt(s.stmt));
                }
            }
            Stmt::Expr(s) => {
                let node = N::ExprStmt(id, s);
                if self.enter(node) {
                    self.expr_at(node, "x", s.x);
                }
            }
            Stmt::Send(s) => {
                let node = N::SendStmt(id, s);
                if self.enter(node) {
                    self.expr_at(node, "chan", s.chan);
                    self.expr_at(node, "value", s.value);
                }
            }
            Stmt::IncDec(s) => {
                let node = N::IncDecStmt(id, s);
                if self.enter(node) {
                    self.expr_at(node, "x", s.x);
                }
            }
            Stmt::Assign(s) => {
                let node = N::AssignStmt(id, s);
                if self.enter(node) {
                    self.exprs(node, "lhs", s.lhs);
                    self.exprs(node, "rhs", s.rhs);
                }
            }
            Stmt::Go(s) => {
                let node = N::GoStmt(id, s);
                if self.enter(node) {
                    self.expr_at(node, "call", s.call);
                }
            }
            Stmt::Defer(s) => {
                let node = N::DeferStmt(id, s);
                if self.enter(node) {
                    self.expr_at(node, "call", s.call);
                }
            }
            Stmt::Return(s) => {
                let node = N::ReturnStmt(id, s);
                if self.enter(node) {
                    self.exprs(node, "results", s.results);
                }
            }
            Stmt::Branch(s) => {
                let node = N::BranchStmt(id, s);
                if self.enter(node)
                    && let Some(label) = s.label
                {
                    self.ident_at(node, "label", label);
                }
            }
            Stmt::Block(b) => self.block(*b),
            Stmt::If(s) => {
                let node = N::IfStmt(id, s);
                if self.enter(node) {
                    self.stmt_opt(node, "init", s.init);
                    self.expr_at(node, "cond", s.cond);
                    self.block_at(node, "body", s.body);
                    self.stmt_opt(node, "els", s.els);
                }
            }
            Stmt::CaseClause(s) => {
                let node = N::CaseClause(id, s);
                if self.enter(node) {
                    self.exprs(node, "list", s.list);
                    self.stmts(node, "body", s.body);
                }
            }
            Stmt::Switch(s) => {
                let node = N::SwitchStmt(id, s);
                if self.enter(node) {
                    self.stmt_opt(node, "init", s.init);
                    self.expr_opt(node, "tag", s.tag);
                    self.block_at(node, "body", s.body);
                }
            }
            Stmt::TypeSwitch(s) => {
                let node = N::TypeSwitchStmt(id, s);
                if self.enter(node) {
                    self.stmt_opt(node, "init", s.init);
                    self.field(node, "assign", |w| w.stmt(s.assign));
                    self.block_at(node, "body", s.body);
                }
            }
            Stmt::CommClause(s) => {
                let node = N::CommClause(id, s);
                if self.enter(node) {
                    self.stmt_opt(node, "comm", s.comm);
                    self.stmts(node, "body", s.body);
                }
            }
            Stmt::Select(s) => {
                let node = N::SelectStmt(id, s);
                if self.enter(node) {
                    self.block_at(node, "body", s.body);
                }
            }
            Stmt::For(s) => {
                let node = N::ForStmt(id, s);
                if self.enter(node) {
                    self.stmt_opt(node, "init", s.init);
                    self.expr_opt(node, "cond", s.cond);
                    self.stmt_opt(node, "post", s.post);
                    self.block_at(node, "body", s.body);
                }
            }
            Stmt::Range(s) => {
                let node = N::RangeStmt(id, s);
                if self.enter(node) {
                    self.expr_opt(node, "key", s.key);
                    self.expr_opt(node, "value", s.value);
                    self.expr_at(node, "x", s.x);
                    self.block_at(node, "body", s.body);
                }
            }
        }
    }

    fn decl(&mut self, id: DeclId) {
        let ast = self.ast;
        match ast.decl(id) {
            Decl::Bad(d) => {
                self.enter(NodeRef::BadDecl(id, d));
            }
            Decl::Gen(d) => {
                let node = NodeRef::GenDecl(id, d);
                if self.enter(node) {
                    for (i, &s) in ast.list(d.specs).iter().enumerate() {
                        self.down(node, Edge::Index("specs", i), |w| w.spec(s));
                    }
                }
            }
            Decl::Func(d) => {
                let node = NodeRef::FuncDecl(id, d);
                if self.enter(node) {
                    self.field_list_opt(node, "recv", d.recv);
                    self.ident_at(node, "name", d.name);
                    self.field(node, "typ", |w| w.func_type(&d.typ));
                    if let Some(body) = d.body {
                        self.block_at(node, "body", body);
                    }
                }
            }
        }
    }

    fn spec(&mut self, id: SpecId) {
        let ast = self.ast;
        match ast.spec(id) {
            Spec::Import(s) => {
                let node = NodeRef::ImportSpec(id, s);
                if self.enter(node) {
                    if let Some(name) = s.name {
                        self.ident_at(node, "name", name);
                    }
                    self.basic_lit_at(node, "path", s.path);
                }
            }
            Spec::Value(s) => {
                let node = NodeRef::ValueSpec(id, s);
                if self.enter(node) {
                    self.idents(node, "names", s.names);
                    self.expr_opt(node, "typ", s.typ);
                    self.exprs(node, "values", s.values);
                }
            }
            Spec::Type(s) => {
                let node = NodeRef::TypeSpec(id, s);
                if self.enter(node) {
                    self.ident_at(node, "name", s.name);
                    self.field_list_opt(node, "type_params", s.type_params);
                    self.expr_opt(node, "typ", s.typ);
                }
            }
        }
    }

    fn file(&mut self) {
        let ast = self.ast;
        let f = &ast.file;
        let node = NodeRef::GoFile(f);
        if self.enter(node) {
            self.ident_at(node, "name", f.name);
            for (i, &d) in ast.list(f.decls).iter().enumerate() {
                self.down(node, Edge::Index("decls", i), |w| w.decl(d));
            }
            for (i, &s) in ast.list(f.imports).iter().enumerate() {
                self.down(node, Edge::Index("imports", i), |w| w.spec(s));
            }
        }
    }
}
