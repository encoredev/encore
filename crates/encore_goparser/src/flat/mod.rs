//! A flat, index-based Go syntax tree: the prototype of a data-oriented
//! alternative to [`crate::goast`].
//!
//! The tree is the same tree `go/parser` builds (every node, field and
//! position of `goast`), stored differently:
//!
//! - **Nodes live in one arena per category** ([`Ast::exprs`],
//!   [`Ast::stmts`], [`Ast::blocks`], …) and refer to each other by `u32`
//!   ids ([`ExprId`], [`StmtId`], …). No node is boxed; dropping a tree frees
//!   a dozen vectors.
//! - **Lists are ranges** ([`List`]) into a shared array per item type, so
//!   building a list allocates nothing.
//! - **Text is a range of the source** ([`Text`]): identifiers, literals and
//!   comments are not copied out of it. The tree keeps the source.
//! - **Shared nodes are shared**: the comment groups a declaration's `doc`
//!   names are the file's own, the file's imports are its import specs, and
//!   parameters declared together (`a, b int`) share one type expression,
//!   as the same pointer does in go/ast.
//!
//! Ids are assigned in creation order, which is deterministic for a given
//! token sequence: an id depends only on the shape of the tree before it,
//! so it is as stable across position-only edits as a pre-order index.
//!
//! [`parse_file`] builds one; [`convert::to_goast`] turns one into the
//! equivalent [`crate::goast::GoFile`] (the oracle the prototype is tested
//! against).

use std::marker::PhantomData;
use std::num::NonZeroU32;
use std::sync::Arc;

use crate::token::{NO_POS, Pos, Token};

pub mod convert;
mod eq;
mod parser;
pub mod visit;

pub use parser::parse_file;

pub use crate::goast::{CHAN_RECV, CHAN_SEND};

// ----------------------------------------------------------------------------
// Ids and lists

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(NonZeroU32);

        impl $name {
            fn new(index: usize) -> Self {
                let n = u32::try_from(index + 1).expect("tree exceeds u32 nodes");
                Self(NonZeroU32::new(n).expect("index + 1 is non-zero"))
            }

            /// The node's index in its arena.
            pub fn index(self) -> usize {
                self.0.get() as usize - 1
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}({})", stringify!($name), self.index())
            }
        }
    };
}

id_type!(
    /// An expression in [`Ast::exprs`].
    ExprId
);
id_type!(
    /// A statement in [`Ast::stmts`].
    StmtId
);
id_type!(
    /// A block in [`Ast::blocks`].
    BlockId
);
id_type!(
    /// A declaration in [`Ast::decls`].
    DeclId
);
id_type!(
    /// A spec in [`Ast::specs`].
    SpecId
);
id_type!(
    /// A field in [`Ast::fields`].
    FieldId
);
id_type!(
    /// A field list in [`Ast::field_lists`].
    FieldListId
);
id_type!(
    /// A comment group in [`Ast::comment_groups`].
    CommentGroupId
);

/// A run of `T`s in the tree's list storage for `T`: `len` items from
/// `start`. Resolve one with [`Ast::list`].
pub struct List<T> {
    start: u32,
    len: u32,
    _item: PhantomData<fn() -> T>,
}

impl<T> List<T> {
    pub const EMPTY: Self = Self {
        start: 0,
        len: 0,
        _item: PhantomData,
    };

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<T> Clone for List<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for List<T> {}
impl<T> PartialEq for List<T> {
    fn eq(&self, other: &Self) -> bool {
        self.start == other.start && self.len == other.len
    }
}
impl<T> Eq for List<T> {}
impl<T> Default for List<T> {
    fn default() -> Self {
        Self::EMPTY
    }
}
impl<T> std::fmt::Debug for List<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "List[{}..+{}]", self.start, self.len)
    }
}

/// An item type with list storage in the tree.
pub trait ListItem: Copy + Sized {
    fn storage(ast: &Ast) -> &Vec<Self>;
    fn storage_mut(ast: &mut Ast) -> &mut Vec<Self>;
}

macro_rules! list_item {
    ($t:ty, $field:ident) => {
        impl ListItem for $t {
            fn storage(ast: &Ast) -> &Vec<Self> {
                &ast.$field
            }
            fn storage_mut(ast: &mut Ast) -> &mut Vec<Self> {
                &mut ast.$field
            }
        }
    };
}

list_item!(ExprId, expr_items);
list_item!(StmtId, stmt_items);
list_item!(DeclId, decl_items);
list_item!(SpecId, spec_items);
list_item!(FieldId, field_items);
list_item!(Ident, ident_items);
list_item!(Comment, comments);
list_item!(CommentGroupId, group_items);

// ----------------------------------------------------------------------------
// Text

/// Text in the tree: a byte range of the source, or (for the few names the
/// parser makes up, like the `_` of a missing identifier) an entry in
/// [`Ast`]'s own strings. Resolve with [`Ast::str`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Text {
    /// The source offset; with [`Text::OWNED`] set, an index into the
    /// tree's own strings.
    start: u32,
    len: u32,
}

impl Text {
    const OWNED: u32 = 1 << 31;

    pub const EMPTY: Self = Self { start: 0, len: 0 };

    /// The text's length in bytes.
    pub fn len(self) -> usize {
        self.len as usize
    }

    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

impl std::fmt::Debug for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.start & Self::OWNED != 0 {
            write!(f, "Text(owned #{})", self.start & !Self::OWNED)
        } else {
            write!(f, "Text({}..+{})", self.start, self.len)
        }
    }
}

// ----------------------------------------------------------------------------
// Nodes. Types and field names follow `goast` (and so go/ast); a child node is
// an id where `goast` boxes it.

macro_rules! node {
    ($(#[$doc:meta])* $name:ident { $($field:ident: $ty:ty),* $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name {
            $(pub $field: $ty,)*
        }

        impl eq::Same for $name {
            fn same(&self, a: &Ast, other: &Self, b: &Ast) -> bool {
                true $(&& eq::Same::same(&self.$field, a, &other.$field, b))*
            }
        }
    };
}

node!(
    /// An identifier: its position and name.
    Ident {
        name_pos: Pos,
        name: Text
    }
);
node!(BasicLit {
    value_pos: Pos,
    value_end: Pos,
    kind: Token,
    value: Text
});

node!(BadExpr { from: Pos, to: Pos });
node!(Ellipsis { ellipsis: Pos, elt: Option<ExprId> });
node!(FuncLit {
    typ: FuncType,
    body: BlockId
});
node!(CompositeLit { typ: Option<ExprId>, lbrace: Pos, elts: List<ExprId>, rbrace: Pos, incomplete: bool });
node!(ParenExpr {
    lparen: Pos,
    x: ExprId,
    rparen: Pos
});
node!(SelectorExpr {
    x: ExprId,
    sel: Ident
});
node!(IndexExpr {
    x: ExprId,
    lbrack: Pos,
    index: ExprId,
    rbrack: Pos
});
node!(IndexListExpr { x: ExprId, lbrack: Pos, indices: List<ExprId>, rbrack: Pos });
node!(SliceExpr {
    x: ExprId, lbrack: Pos, low: Option<ExprId>, high: Option<ExprId>, max: Option<ExprId>,
    slice3: bool, rbrack: Pos,
});
node!(TypeAssertExpr { x: ExprId, lparen: Pos, typ: Option<ExprId>, rparen: Pos });
node!(CallExpr { fun: ExprId, lparen: Pos, args: List<ExprId>, ellipsis: Pos, rparen: Pos });
node!(StarExpr {
    star: Pos,
    x: ExprId
});
node!(UnaryExpr {
    op_pos: Pos,
    op: Token,
    x: ExprId
});
node!(BinaryExpr {
    x: ExprId,
    op_pos: Pos,
    op: Token,
    y: ExprId
});
node!(KeyValueExpr {
    key: ExprId,
    colon: Pos,
    value: ExprId
});
node!(ArrayType { lbrack: Pos, len: Option<ExprId>, elt: ExprId });
node!(StructType {
    struct_pos: Pos,
    fields: FieldListId,
    incomplete: bool
});
node!(FuncType {
    func: Pos, type_params: Option<FieldListId>, params: Option<FieldListId>,
    results: Option<FieldListId>,
});
node!(InterfaceType {
    interface: Pos,
    methods: FieldListId,
    incomplete: bool
});
node!(MapType {
    map: Pos,
    key: ExprId,
    value: ExprId
});
node!(ChanType {
    begin: Pos,
    arrow: Pos,
    dir: i32,
    value: ExprId
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expr {
    Bad(BadExpr),
    Ident(Ident),
    Ellipsis(Ellipsis),
    BasicLit(BasicLit),
    FuncLit(FuncLit),
    CompositeLit(CompositeLit),
    Paren(ParenExpr),
    Selector(SelectorExpr),
    Index(IndexExpr),
    IndexList(IndexListExpr),
    Slice(SliceExpr),
    TypeAssert(TypeAssertExpr),
    Call(CallExpr),
    Star(StarExpr),
    Unary(UnaryExpr),
    Binary(BinaryExpr),
    KeyValue(KeyValueExpr),
    Array(ArrayType),
    Struct(StructType),
    Func(FuncType),
    Interface(InterfaceType),
    Map(MapType),
    Chan(ChanType),
}

node!(BlockStmt { lbrace: Pos, list: List<StmtId>, rbrace: Pos });
node!(BadStmt { from: Pos, to: Pos });
node!(DeclStmt { decl: DeclId });
node!(EmptyStmt {
    semicolon: Pos,
    implicit: bool
});
node!(LabeledStmt {
    label: Ident,
    colon: Pos,
    stmt: StmtId
});
node!(ExprStmt { x: ExprId });
node!(SendStmt {
    chan: ExprId,
    arrow: Pos,
    value: ExprId
});
node!(IncDecStmt {
    x: ExprId,
    tok_pos: Pos,
    tok: Token
});
node!(AssignStmt { lhs: List<ExprId>, tok_pos: Pos, tok: Token, rhs: List<ExprId> });
node!(
    /// `go f()`: `call` is always an [`Expr::Call`].
    GoStmt {
        go: Pos,
        call: ExprId
    }
);
node!(
    /// `defer f()`: `call` is always an [`Expr::Call`].
    DeferStmt {
        defer: Pos,
        call: ExprId
    }
);
node!(ReturnStmt { return_pos: Pos, results: List<ExprId> });
node!(BranchStmt { tok_pos: Pos, tok: Token, label: Option<Ident> });
node!(IfStmt { if_pos: Pos, init: Option<StmtId>, cond: ExprId, body: BlockId, els: Option<StmtId> });
node!(CaseClause { case: Pos, list: List<ExprId>, colon: Pos, body: List<StmtId> });
node!(SwitchStmt { switch: Pos, init: Option<StmtId>, tag: Option<ExprId>, body: BlockId });
node!(TypeSwitchStmt { switch: Pos, init: Option<StmtId>, assign: StmtId, body: BlockId });
node!(CommClause { case: Pos, comm: Option<StmtId>, colon: Pos, body: List<StmtId> });
node!(SelectStmt {
    select: Pos,
    body: BlockId
});
node!(ForStmt {
    for_pos: Pos, init: Option<StmtId>, cond: Option<ExprId>, post: Option<StmtId>, body: BlockId,
});
node!(RangeStmt {
    for_pos: Pos, key: Option<ExprId>, value: Option<ExprId>, tok_pos: Pos, tok: Token,
    range: Pos, x: ExprId, body: BlockId,
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stmt {
    Bad(BadStmt),
    Decl(DeclStmt),
    Empty(EmptyStmt),
    Labeled(LabeledStmt),
    Expr(ExprStmt),
    Send(SendStmt),
    IncDec(IncDecStmt),
    Assign(AssignStmt),
    Go(GoStmt),
    Defer(DeferStmt),
    Return(ReturnStmt),
    Branch(BranchStmt),
    Block(BlockId),
    If(IfStmt),
    CaseClause(CaseClause),
    Switch(SwitchStmt),
    TypeSwitch(TypeSwitchStmt),
    CommClause(CommClause),
    Select(SelectStmt),
    For(ForStmt),
    Range(RangeStmt),
}

node!(BadDecl { from: Pos, to: Pos });
node!(GenDecl {
    doc: Option<CommentGroupId>, tok_pos: Pos, tok: Token, lparen: Pos, specs: List<SpecId>,
    rparen: Pos,
});
node!(FuncDecl {
    doc: Option<CommentGroupId>, recv: Option<FieldListId>, name: Ident, typ: FuncType,
    body: Option<BlockId>,
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decl {
    Bad(BadDecl),
    Gen(GenDecl),
    Func(FuncDecl),
}

node!(ImportSpec {
    doc: Option<CommentGroupId>, name: Option<Ident>, path: BasicLit,
    comment: Option<CommentGroupId>, end_pos: Pos,
});
node!(ValueSpec {
    doc: Option<CommentGroupId>, names: List<Ident>, typ: Option<ExprId>, values: List<ExprId>,
    comment: Option<CommentGroupId>,
});
node!(TypeSpec {
    doc: Option<CommentGroupId>, name: Ident, type_params: Option<FieldListId>, assign: Pos,
    typ: Option<ExprId>, comment: Option<CommentGroupId>,
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spec {
    Import(ImportSpec),
    Value(ValueSpec),
    Type(TypeSpec),
}

node!(Field {
    doc: Option<CommentGroupId>, names: List<Ident>, typ: Option<ExprId>, tag: Option<BasicLit>,
    comment: Option<CommentGroupId>,
});
node!(FieldList { opening: Pos, list: List<FieldId>, closing: Pos });
node!(Comment {
    slash: Pos,
    text: Text
});
node!(/// Adjacent comments: a run of [`Ast`]'s comments.
    CommentGroup { list: List<Comment> });

/// The file node: what `goast::GoFile` holds outside its declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub doc: Option<CommentGroupId>,
    pub package: Pos,
    pub name: Ident,
    pub decls: List<DeclId>,
    pub file_start: Pos,
    pub file_end: Pos,
    /// The file's import specs, in order (also reachable through `decls`).
    pub imports: List<SpecId>,
    pub go_version: String,
    /// Every comment group, in order.
    pub comments: List<CommentGroupId>,
}

// ----------------------------------------------------------------------------
// The tree

/// A parsed Go file.
#[derive(Debug, Clone)]
pub struct Ast {
    source: Arc<str>,
    owned: Vec<Box<str>>,

    pub exprs: Vec<Expr>,
    pub stmts: Vec<Stmt>,
    pub blocks: Vec<BlockStmt>,
    pub decls: Vec<Decl>,
    pub specs: Vec<Spec>,
    pub fields: Vec<Field>,
    pub field_lists: Vec<FieldList>,
    pub comments: Vec<Comment>,
    pub comment_groups: Vec<CommentGroup>,

    expr_items: Vec<ExprId>,
    stmt_items: Vec<StmtId>,
    decl_items: Vec<DeclId>,
    spec_items: Vec<SpecId>,
    field_items: Vec<FieldId>,
    ident_items: Vec<Ident>,
    group_items: Vec<CommentGroupId>,

    pub file: File,
}

impl Ast {
    fn new(source: Arc<str>) -> Self {
        Ast {
            source,
            owned: Vec::new(),
            exprs: Vec::new(),
            stmts: Vec::new(),
            blocks: Vec::new(),
            decls: Vec::new(),
            specs: Vec::new(),
            fields: Vec::new(),
            field_lists: Vec::new(),
            comments: Vec::new(),
            comment_groups: Vec::new(),
            expr_items: Vec::new(),
            stmt_items: Vec::new(),
            decl_items: Vec::new(),
            spec_items: Vec::new(),
            field_items: Vec::new(),
            ident_items: Vec::new(),
            group_items: Vec::new(),
            file: File {
                doc: None,
                package: NO_POS,
                name: Ident {
                    name_pos: NO_POS,
                    name: Text::EMPTY,
                },
                decls: List::EMPTY,
                file_start: NO_POS,
                file_end: NO_POS,
                imports: List::EMPTY,
                go_version: String::new(),
                comments: List::EMPTY,
            },
        }
    }

    /// The source the tree was parsed from.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// A text's string.
    pub fn str(&self, text: Text) -> &str {
        if text.start & Text::OWNED != 0 {
            &self.owned[(text.start & !Text::OWNED) as usize]
        } else {
            let start = text.start as usize;
            &self.source[start..start + text.len as usize]
        }
    }

    /// A list's items.
    pub fn list<T: ListItem>(&self, list: List<T>) -> &[T] {
        let start = list.start as usize;
        &T::storage(self)[start..start + list.len as usize]
    }

    pub fn expr(&self, id: ExprId) -> &Expr {
        &self.exprs[id.index()]
    }
    pub fn stmt(&self, id: StmtId) -> &Stmt {
        &self.stmts[id.index()]
    }
    pub fn block(&self, id: BlockId) -> &BlockStmt {
        &self.blocks[id.index()]
    }
    pub fn decl(&self, id: DeclId) -> &Decl {
        &self.decls[id.index()]
    }
    pub fn spec(&self, id: SpecId) -> &Spec {
        &self.specs[id.index()]
    }
    pub fn field(&self, id: FieldId) -> &Field {
        &self.fields[id.index()]
    }
    pub fn field_list(&self, id: FieldListId) -> &FieldList {
        &self.field_lists[id.index()]
    }
    pub fn comment_group(&self, id: CommentGroupId) -> &CommentGroup {
        &self.comment_groups[id.index()]
    }

    /// The heap bytes the tree holds, the source excluded.
    pub fn heap_bytes(&self) -> usize {
        fn v<T>(v: &Vec<T>) -> usize {
            v.capacity() * std::mem::size_of::<T>()
        }
        v(&self.exprs)
            + v(&self.stmts)
            + v(&self.blocks)
            + v(&self.decls)
            + v(&self.specs)
            + v(&self.fields)
            + v(&self.field_lists)
            + v(&self.comments)
            + v(&self.comment_groups)
            + v(&self.expr_items)
            + v(&self.stmt_items)
            + v(&self.decl_items)
            + v(&self.spec_items)
            + v(&self.field_items)
            + v(&self.ident_items)
            + v(&self.group_items)
            + self.owned.iter().map(|s| s.len() + 16).sum::<usize>()
            + self.file.go_version.capacity()
    }

    // ------------------------------------------------------------------
    // Building (the parser's side).

    /// Returns the arenas' spare capacity: a parsed tree does not grow.
    fn shrink(&mut self) {
        self.exprs.shrink_to_fit();
        self.stmts.shrink_to_fit();
        self.blocks.shrink_to_fit();
        self.decls.shrink_to_fit();
        self.specs.shrink_to_fit();
        self.fields.shrink_to_fit();
        self.field_lists.shrink_to_fit();
        self.comments.shrink_to_fit();
        self.comment_groups.shrink_to_fit();
        self.expr_items.shrink_to_fit();
        self.stmt_items.shrink_to_fit();
        self.decl_items.shrink_to_fit();
        self.spec_items.shrink_to_fit();
        self.field_items.shrink_to_fit();
        self.ident_items.shrink_to_fit();
        self.group_items.shrink_to_fit();
    }

    fn push_expr(&mut self, e: Expr) -> ExprId {
        self.exprs.push(e);
        ExprId::new(self.exprs.len() - 1)
    }
    fn push_stmt(&mut self, s: Stmt) -> StmtId {
        self.stmts.push(s);
        StmtId::new(self.stmts.len() - 1)
    }
    fn push_block(&mut self, b: BlockStmt) -> BlockId {
        self.blocks.push(b);
        BlockId::new(self.blocks.len() - 1)
    }
    fn push_decl(&mut self, d: Decl) -> DeclId {
        self.decls.push(d);
        DeclId::new(self.decls.len() - 1)
    }
    fn push_spec(&mut self, s: Spec) -> SpecId {
        self.specs.push(s);
        SpecId::new(self.specs.len() - 1)
    }
    fn push_field(&mut self, f: Field) -> FieldId {
        self.fields.push(f);
        FieldId::new(self.fields.len() - 1)
    }
    fn push_field_list(&mut self, f: FieldList) -> FieldListId {
        self.field_lists.push(f);
        FieldListId::new(self.field_lists.len() - 1)
    }
    fn push_comment_group(&mut self, g: CommentGroup) -> CommentGroupId {
        self.comment_groups.push(g);
        CommentGroupId::new(self.comment_groups.len() - 1)
    }

    /// Stores `items` as a list.
    fn push_list<T: ListItem>(&mut self, items: impl IntoIterator<Item = T>) -> List<T> {
        let storage = T::storage_mut(self);
        let start = storage.len();
        storage.extend(items);
        let len = storage.len() - start;
        if len == 0 {
            return List::EMPTY;
        }
        List {
            start: start as u32,
            len: len as u32,
            _item: PhantomData,
        }
    }

    /// A list of the items from `start` to the end of their storage.
    fn list_from<T: ListItem>(&self, start: usize) -> List<T> {
        let len = T::storage(self).len() - start;
        if len == 0 {
            return List::EMPTY;
        }
        List {
            start: start as u32,
            len: len as u32,
            _item: PhantomData,
        }
    }

    /// The source text `len` bytes from `offset`.
    fn source_text(&self, offset: usize, len: usize) -> Text {
        debug_assert!(offset + len <= self.source.len());
        Text {
            start: offset as u32,
            len: len as u32,
        }
    }

    /// A text the source does not hold.
    fn owned_text(&mut self, s: &str) -> Text {
        self.owned.push(s.into());
        Text {
            start: (self.owned.len() - 1) as u32 | Text::OWNED,
            len: s.len() as u32,
        }
    }

    // ------------------------------------------------------------------
    // Positions: go/ast's `Pos`/`End`, as `goast` ports them.

    pub fn expr_pos(&self, id: ExprId) -> Pos {
        match *self.expr(id) {
            Expr::Bad(BadExpr { from, .. }) => from,
            Expr::Ident(id) => id.name_pos,
            Expr::Ellipsis(Ellipsis { ellipsis, .. }) => ellipsis,
            Expr::BasicLit(lit) => lit.value_pos,
            Expr::FuncLit(FuncLit { typ, .. }) => self.func_type_pos(&typ),
            Expr::CompositeLit(CompositeLit { typ, lbrace, .. }) => match typ {
                Some(t) => self.expr_pos(t),
                None => lbrace,
            },
            Expr::Paren(ParenExpr { lparen, .. }) => lparen,
            Expr::Selector(SelectorExpr { x, .. })
            | Expr::Index(IndexExpr { x, .. })
            | Expr::IndexList(IndexListExpr { x, .. })
            | Expr::Slice(SliceExpr { x, .. })
            | Expr::TypeAssert(TypeAssertExpr { x, .. })
            | Expr::Binary(BinaryExpr { x, .. }) => self.expr_pos(x),
            Expr::Call(c) => self.expr_pos(c.fun),
            Expr::Star(StarExpr { star, .. }) => star,
            Expr::Unary(UnaryExpr { op_pos, .. }) => op_pos,
            Expr::KeyValue(KeyValueExpr { key, .. }) => self.expr_pos(key),
            Expr::Array(ArrayType { lbrack, .. }) => lbrack,
            Expr::Struct(StructType { struct_pos, .. }) => struct_pos,
            Expr::Func(typ) => self.func_type_pos(&typ),
            Expr::Interface(InterfaceType { interface, .. }) => interface,
            Expr::Map(MapType { map, .. }) => map,
            Expr::Chan(ChanType { begin, .. }) => begin,
        }
    }

    pub fn expr_end(&self, id: ExprId) -> Pos {
        match *self.expr(id) {
            Expr::Bad(BadExpr { to, .. }) => to,
            Expr::Ident(id) => self.ident_end(id),
            Expr::Ellipsis(Ellipsis { ellipsis, elt }) => match elt {
                Some(e) => self.expr_end(e),
                None => Pos(ellipsis.0 + 3),
            },
            Expr::BasicLit(lit) => self.basic_lit_end(lit),
            Expr::FuncLit(FuncLit { body, .. }) => self.block_end(body),
            Expr::CompositeLit(CompositeLit { rbrace, .. }) => Pos(rbrace.0 + 1),
            Expr::Paren(ParenExpr { rparen, .. }) => Pos(rparen.0 + 1),
            Expr::Selector(SelectorExpr { sel, .. }) => self.ident_end(sel),
            Expr::Index(IndexExpr { rbrack, .. })
            | Expr::IndexList(IndexListExpr { rbrack, .. })
            | Expr::Slice(SliceExpr { rbrack, .. }) => Pos(rbrack.0 + 1),
            Expr::TypeAssert(TypeAssertExpr { rparen, .. }) => Pos(rparen.0 + 1),
            Expr::Call(c) => Pos(c.rparen.0 + 1),
            Expr::Star(StarExpr { x, .. }) | Expr::Unary(UnaryExpr { x, .. }) => self.expr_end(x),
            Expr::Binary(BinaryExpr { y, .. }) => self.expr_end(y),
            Expr::KeyValue(KeyValueExpr { value, .. }) => self.expr_end(value),
            Expr::Array(ArrayType { elt, .. }) => self.expr_end(elt),
            Expr::Struct(StructType { fields, .. }) => self.field_list_end(fields),
            Expr::Func(typ) => self.func_type_end(&typ),
            Expr::Interface(InterfaceType { methods, .. }) => self.field_list_end(methods),
            Expr::Map(MapType { value, .. }) | Expr::Chan(ChanType { value, .. }) => {
                self.expr_end(value)
            }
        }
    }

    pub fn ident_end(&self, id: Ident) -> Pos {
        Pos(id.name_pos.0 + id.name.len as i32)
    }

    pub fn basic_lit_end(&self, lit: BasicLit) -> Pos {
        if lit.value_end.is_valid() {
            lit.value_end
        } else {
            Pos(lit.value_pos.0 + lit.value.len as i32)
        }
    }

    pub fn func_type_pos(&self, typ: &FuncType) -> Pos {
        if typ.func.is_valid() || typ.params.is_none() {
            typ.func
        } else {
            typ.params.map(|p| self.field_list_pos(p)).unwrap_or(NO_POS)
        }
    }

    pub fn func_type_end(&self, typ: &FuncType) -> Pos {
        match typ.results {
            Some(r) => self.field_list_end(r),
            None => typ.params.map(|p| self.field_list_end(p)).unwrap_or(NO_POS),
        }
    }

    pub fn field_pos(&self, id: FieldId) -> Pos {
        let f = self.field(id);
        if let Some(first) = self.list(f.names).first() {
            first.name_pos
        } else if let Some(t) = f.typ {
            self.expr_pos(t)
        } else {
            NO_POS
        }
    }

    pub fn field_end(&self, id: FieldId) -> Pos {
        let f = self.field(id);
        if let Some(tag) = f.tag {
            self.basic_lit_end(tag)
        } else if let Some(t) = f.typ {
            self.expr_end(t)
        } else if let Some(last) = self.list(f.names).last() {
            self.ident_end(*last)
        } else {
            NO_POS
        }
    }

    pub fn field_list_pos(&self, id: FieldListId) -> Pos {
        let fl = self.field_list(id);
        if fl.opening.is_valid() {
            fl.opening
        } else {
            self.list(fl.list)
                .first()
                .map(|&f| self.field_pos(f))
                .unwrap_or(NO_POS)
        }
    }

    pub fn field_list_end(&self, id: FieldListId) -> Pos {
        let fl = self.field_list(id);
        if fl.closing.is_valid() {
            Pos(fl.closing.0 + 1)
        } else {
            self.list(fl.list)
                .last()
                .map(|&f| self.field_end(f))
                .unwrap_or(NO_POS)
        }
    }

    pub fn block_end(&self, id: BlockId) -> Pos {
        let b = self.block(id);
        if b.rbrace.is_valid() {
            Pos(b.rbrace.0 + 1)
        } else if let Some(&last) = self.list(b.list).last() {
            self.stmt_end(last)
        } else {
            Pos(b.lbrace.0 + 1)
        }
    }

    pub fn stmt_pos(&self, id: StmtId) -> Pos {
        match *self.stmt(id) {
            Stmt::Bad(BadStmt { from, .. }) => from,
            Stmt::Decl(d) => self.decl_pos(d.decl),
            Stmt::Empty(EmptyStmt { semicolon, .. }) => semicolon,
            Stmt::Labeled(LabeledStmt { label, .. }) => label.name_pos,
            Stmt::Expr(s) => self.expr_pos(s.x),
            Stmt::Send(SendStmt { chan, .. }) => self.expr_pos(chan),
            Stmt::IncDec(IncDecStmt { x, .. }) => self.expr_pos(x),
            Stmt::Assign(AssignStmt { lhs, .. }) => self
                .list(lhs)
                .first()
                .map(|&e| self.expr_pos(e))
                .unwrap_or(NO_POS),
            Stmt::Go(s) => s.go,
            Stmt::Defer(s) => s.defer,
            Stmt::Return(ReturnStmt { return_pos, .. }) => return_pos,
            Stmt::Branch(BranchStmt { tok_pos, .. }) => tok_pos,
            Stmt::Block(b) => self.block(b).lbrace,
            Stmt::If(IfStmt { if_pos, .. }) => if_pos,
            Stmt::CaseClause(CaseClause { case, .. })
            | Stmt::CommClause(CommClause { case, .. }) => case,
            Stmt::Switch(SwitchStmt { switch, .. })
            | Stmt::TypeSwitch(TypeSwitchStmt { switch, .. }) => switch,
            Stmt::Select(SelectStmt { select, .. }) => select,
            Stmt::For(ForStmt { for_pos, .. }) | Stmt::Range(RangeStmt { for_pos, .. }) => for_pos,
        }
    }

    pub fn stmt_end(&self, id: StmtId) -> Pos {
        match *self.stmt(id) {
            Stmt::Bad(BadStmt { to, .. }) => to,
            Stmt::Decl(d) => self.decl_end(d.decl),
            Stmt::Empty(EmptyStmt {
                semicolon,
                implicit,
            }) => {
                if implicit {
                    semicolon
                } else {
                    Pos(semicolon.0 + 1)
                }
            }
            Stmt::Labeled(LabeledStmt { stmt, .. }) => self.stmt_end(stmt),
            Stmt::Expr(s) => self.expr_end(s.x),
            Stmt::Send(SendStmt { value, .. }) => self.expr_end(value),
            Stmt::IncDec(IncDecStmt { tok_pos, .. }) => Pos(tok_pos.0 + 2),
            Stmt::Assign(AssignStmt { rhs, .. }) => self
                .list(rhs)
                .last()
                .map(|&e| self.expr_end(e))
                .unwrap_or(NO_POS),
            Stmt::Go(GoStmt { call, .. }) | Stmt::Defer(DeferStmt { call, .. }) => {
                self.expr_end(call)
            }
            Stmt::Return(ReturnStmt {
                return_pos,
                results,
            }) => match self.list(results).last() {
                Some(&last) => self.expr_end(last),
                None => Pos(return_pos.0 + 6),
            },
            Stmt::Branch(BranchStmt {
                tok_pos,
                tok,
                label,
            }) => match label {
                Some(l) => self.ident_end(l),
                None => Pos(tok_pos.0 + tok.as_str().len() as i32),
            },
            Stmt::Block(b) => self.block_end(b),
            Stmt::If(IfStmt { body, els, .. }) => match els {
                Some(e) => self.stmt_end(e),
                None => self.block_end(body),
            },
            Stmt::CaseClause(CaseClause { colon, body, .. })
            | Stmt::CommClause(CommClause { colon, body, .. }) => match self.list(body).last() {
                Some(&last) => self.stmt_end(last),
                None => Pos(colon.0 + 1),
            },
            Stmt::Switch(SwitchStmt { body, .. })
            | Stmt::TypeSwitch(TypeSwitchStmt { body, .. })
            | Stmt::Select(SelectStmt { body, .. })
            | Stmt::For(ForStmt { body, .. })
            | Stmt::Range(RangeStmt { body, .. }) => self.block_end(body),
        }
    }

    pub fn decl_pos(&self, id: DeclId) -> Pos {
        match *self.decl(id) {
            Decl::Bad(BadDecl { from, .. }) => from,
            Decl::Gen(GenDecl { tok_pos, .. }) => tok_pos,
            Decl::Func(FuncDecl { typ, .. }) => self.func_type_pos(&typ),
        }
    }

    pub fn decl_end(&self, id: DeclId) -> Pos {
        match *self.decl(id) {
            Decl::Bad(BadDecl { to, .. }) => to,
            Decl::Gen(GenDecl { rparen, specs, .. }) => {
                if rparen.is_valid() {
                    Pos(rparen.0 + 1)
                } else {
                    self.list(specs)
                        .first()
                        .map(|&s| self.spec_end(s))
                        .unwrap_or(NO_POS)
                }
            }
            Decl::Func(FuncDecl { typ, body, .. }) => match body {
                Some(b) => self.block_end(b),
                None => self.func_type_end(&typ),
            },
        }
    }

    pub fn spec_pos(&self, id: SpecId) -> Pos {
        match *self.spec(id) {
            Spec::Import(ImportSpec { name, path, .. }) => match name {
                Some(n) => n.name_pos,
                None => path.value_pos,
            },
            Spec::Value(ValueSpec { names, .. }) => self
                .list(names)
                .first()
                .map(|n| n.name_pos)
                .unwrap_or(NO_POS),
            Spec::Type(TypeSpec { name, .. }) => name.name_pos,
        }
    }

    pub fn spec_end(&self, id: SpecId) -> Pos {
        match *self.spec(id) {
            Spec::Import(ImportSpec { path, end_pos, .. }) => {
                if end_pos != NO_POS {
                    end_pos
                } else {
                    self.basic_lit_end(path)
                }
            }
            Spec::Value(ValueSpec {
                names, typ, values, ..
            }) => {
                if let Some(&last) = self.list(values).last() {
                    self.expr_end(last)
                } else if let Some(t) = typ {
                    self.expr_end(t)
                } else {
                    self.list(names)
                        .last()
                        .map(|&n| self.ident_end(n))
                        .unwrap_or(NO_POS)
                }
            }
            Spec::Type(TypeSpec { typ, .. }) => typ.map(|t| self.expr_end(t)).unwrap_or(NO_POS),
        }
    }
}
