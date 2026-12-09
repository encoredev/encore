//! A typed Go abstract syntax tree, mirroring the official `go/ast` package.
//!
//! Each node knows its `pos()`/`end()` (faithfully ported from go/ast's `Node`
//! interface methods) and can serialize itself with [`ToValue::to_value`] into a
//! `serde_json::Value` that is byte-for-byte compatible with the JSON the Go
//! oracle produces via reflection (`normalize` in tests/oracle/main.go): every
//! node becomes an object tagged with `"node": "*go/ast.<TypeName>"`, with the
//! `Pos`/`End` positions injected and every exported field rendered. Positions
//! are emitted as `token.Position` structs, `token.Token` values as their
//! string form, nil pointers/interfaces as `null`, and nil slices as `null`
//! (non-nil empty slices never occur in parser output).

use crate::token::{FileSet, NO_POS, Pos, Token};
use encore_goparser_derive::{EqIgnorePos, Visit};
use serde_json::{Map, Value};

/// Channel direction, matching `go/ast`'s `ChanDir` (SEND = 1, RECV = 2).
pub const CHAN_SEND: i32 = 1;
pub const CHAN_RECV: i32 = 2;

/// Common interface for AST nodes: position span and JSON serialization.
pub trait ToValue {
    fn pos(&self) -> Pos;
    fn end(&self) -> Pos;
    fn to_value(&self, file: &FileSet) -> Value;
}

// ----------------------------------------------------------------------------
// Serialization helpers

/// Convert a `Pos` into the JSON position object (`token.Position` struct order).
fn pos_value(file: &FileSet, pos: Pos) -> Value {
    serde_json::to_value(file.position(pos)).expect("position serializes")
}

/// Build a node object: inserts the supplied fields plus `node`, `Pos`, `End`,
/// then sorts keys lexicographically to match Go's `encoding/json` map output.
fn node(name: &str, file: &FileSet, pos: Pos, end: Pos, mut fields: Vec<(&str, Value)>) -> Value {
    fields.push(("node", Value::String(name.to_string())));
    fields.push(("Pos", pos_value(file, pos)));
    fields.push(("End", pos_value(file, end)));
    fields.sort_by(|a, b| a.0.cmp(b.0));
    let map: Map<String, Value> = fields
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    Value::Object(map)
}

fn opt<T: ToValue>(file: &FileSet, value: &Option<T>) -> Value {
    match value {
        Some(v) => v.to_value(file),
        None => Value::Null,
    }
}

fn opt_box<T: ToValue>(file: &FileSet, value: &Option<Box<T>>) -> Value {
    match value {
        Some(v) => v.to_value(file),
        None => Value::Null,
    }
}

/// Render a slice. An empty slice serializes to `null` (Go nil slice), matching
/// the parser, which only ever leaves such slices nil rather than non-nil empty.
fn list<T: ToValue>(file: &FileSet, items: &[T]) -> Value {
    if items.is_empty() {
        Value::Null
    } else {
        Value::Array(items.iter().map(|item| item.to_value(file)).collect())
    }
}

fn tok_value(tok: Token) -> Value {
    Value::String(tok.as_str().to_string())
}

// ----------------------------------------------------------------------------
// Expressions

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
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

macro_rules! expr_dispatch {
    ($self:ident, $node:ident, $body:expr) => {
        match $self {
            Expr::Bad($node) => $body,
            Expr::Ident($node) => $body,
            Expr::Ellipsis($node) => $body,
            Expr::BasicLit($node) => $body,
            Expr::FuncLit($node) => $body,
            Expr::CompositeLit($node) => $body,
            Expr::Paren($node) => $body,
            Expr::Selector($node) => $body,
            Expr::Index($node) => $body,
            Expr::IndexList($node) => $body,
            Expr::Slice($node) => $body,
            Expr::TypeAssert($node) => $body,
            Expr::Call($node) => $body,
            Expr::Star($node) => $body,
            Expr::Unary($node) => $body,
            Expr::Binary($node) => $body,
            Expr::KeyValue($node) => $body,
            Expr::Array($node) => $body,
            Expr::Struct($node) => $body,
            Expr::Func($node) => $body,
            Expr::Interface($node) => $body,
            Expr::Map($node) => $body,
            Expr::Chan($node) => $body,
        }
    };
}

impl ToValue for Expr {
    fn pos(&self) -> Pos {
        expr_dispatch!(self, n, n.pos())
    }
    fn end(&self) -> Pos {
        expr_dispatch!(self, n, n.end())
    }
    fn to_value(&self, file: &FileSet) -> Value {
        expr_dispatch!(self, n, n.to_value(file))
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct BadExpr {
    pub from: Pos,
    pub to: Pos,
}
impl ToValue for BadExpr {
    fn pos(&self) -> Pos {
        self.from
    }
    fn end(&self) -> Pos {
        self.to
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.BadExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("From", pos_value(file, self.from)),
                ("To", pos_value(file, self.to)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct Ident {
    pub name_pos: Pos,
    pub name: String,
}
impl ToValue for Ident {
    fn pos(&self) -> Pos {
        self.name_pos
    }
    fn end(&self) -> Pos {
        Pos(self.name_pos.0 + self.name.len() as i32)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.Ident",
            file,
            self.pos(),
            self.end(),
            vec![
                ("NamePos", pos_value(file, self.name_pos)),
                ("Name", Value::String(self.name.clone())),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct Ellipsis {
    pub ellipsis: Pos,
    pub elt: Option<Box<Expr>>,
}
impl ToValue for Ellipsis {
    fn pos(&self) -> Pos {
        self.ellipsis
    }
    fn end(&self) -> Pos {
        match &self.elt {
            Some(elt) => elt.end(),
            None => Pos(self.ellipsis.0 + 3),
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.Ellipsis",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Ellipsis", pos_value(file, self.ellipsis)),
                ("Elt", opt_box(file, &self.elt)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct BasicLit {
    pub value_pos: Pos,
    /// The position immediately after the literal, as Go 1.27's go/ast has
    /// it; [`NO_POS`] for one the parser did not read.
    pub value_end: Pos,
    pub kind: Token,
    pub value: String,
}
impl ToValue for BasicLit {
    fn pos(&self) -> Pos {
        self.value_pos
    }
    fn end(&self) -> Pos {
        if self.value_end.is_valid() {
            return self.value_end;
        }
        // Not from the parser: go/ast's heuristic, wrong for a raw string
        // that held carriage returns.
        Pos(self.value_pos.0 + self.value.len() as i32)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.BasicLit",
            file,
            self.pos(),
            self.end(),
            vec![
                ("ValuePos", pos_value(file, self.value_pos)),
                ("ValueEnd", pos_value(file, self.value_end)),
                ("Kind", tok_value(self.kind)),
                ("Value", Value::String(self.value.clone())),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct FuncLit {
    pub typ: FuncType,
    pub body: BlockStmt,
}
impl ToValue for FuncLit {
    fn pos(&self) -> Pos {
        self.typ.pos()
    }
    fn end(&self) -> Pos {
        self.body.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.FuncLit",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Type", self.typ.to_value(file)),
                ("Body", self.body.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct CompositeLit {
    pub typ: Option<Box<Expr>>,
    pub lbrace: Pos,
    pub elts: Vec<Expr>,
    pub rbrace: Pos,
    pub incomplete: bool,
}
impl ToValue for CompositeLit {
    fn pos(&self) -> Pos {
        match &self.typ {
            Some(typ) => typ.pos(),
            None => self.lbrace,
        }
    }
    fn end(&self) -> Pos {
        Pos(self.rbrace.0 + 1)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.CompositeLit",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Type", opt_box(file, &self.typ)),
                ("Lbrace", pos_value(file, self.lbrace)),
                ("Elts", list(file, &self.elts)),
                ("Rbrace", pos_value(file, self.rbrace)),
                ("Incomplete", Value::Bool(self.incomplete)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct ParenExpr {
    pub lparen: Pos,
    pub x: Box<Expr>,
    pub rparen: Pos,
}
impl ToValue for ParenExpr {
    fn pos(&self) -> Pos {
        self.lparen
    }
    fn end(&self) -> Pos {
        Pos(self.rparen.0 + 1)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.ParenExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Lparen", pos_value(file, self.lparen)),
                ("X", self.x.to_value(file)),
                ("Rparen", pos_value(file, self.rparen)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct SelectorExpr {
    pub x: Box<Expr>,
    pub sel: Ident,
}
impl ToValue for SelectorExpr {
    fn pos(&self) -> Pos {
        self.x.pos()
    }
    fn end(&self) -> Pos {
        self.sel.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.SelectorExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("X", self.x.to_value(file)),
                ("Sel", self.sel.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct IndexExpr {
    pub x: Box<Expr>,
    pub lbrack: Pos,
    pub index: Box<Expr>,
    pub rbrack: Pos,
}
impl ToValue for IndexExpr {
    fn pos(&self) -> Pos {
        self.x.pos()
    }
    fn end(&self) -> Pos {
        Pos(self.rbrack.0 + 1)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.IndexExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("X", self.x.to_value(file)),
                ("Lbrack", pos_value(file, self.lbrack)),
                ("Index", self.index.to_value(file)),
                ("Rbrack", pos_value(file, self.rbrack)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct IndexListExpr {
    pub x: Box<Expr>,
    pub lbrack: Pos,
    pub indices: Vec<Expr>,
    pub rbrack: Pos,
}
impl ToValue for IndexListExpr {
    fn pos(&self) -> Pos {
        self.x.pos()
    }
    fn end(&self) -> Pos {
        Pos(self.rbrack.0 + 1)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.IndexListExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("X", self.x.to_value(file)),
                ("Lbrack", pos_value(file, self.lbrack)),
                ("Indices", list(file, &self.indices)),
                ("Rbrack", pos_value(file, self.rbrack)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct SliceExpr {
    pub x: Box<Expr>,
    pub lbrack: Pos,
    pub low: Option<Box<Expr>>,
    pub high: Option<Box<Expr>>,
    pub max: Option<Box<Expr>>,
    pub slice3: bool,
    pub rbrack: Pos,
}
impl ToValue for SliceExpr {
    fn pos(&self) -> Pos {
        self.x.pos()
    }
    fn end(&self) -> Pos {
        Pos(self.rbrack.0 + 1)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.SliceExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("X", self.x.to_value(file)),
                ("Lbrack", pos_value(file, self.lbrack)),
                ("Low", opt_box(file, &self.low)),
                ("High", opt_box(file, &self.high)),
                ("Max", opt_box(file, &self.max)),
                ("Slice3", Value::Bool(self.slice3)),
                ("Rbrack", pos_value(file, self.rbrack)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct TypeAssertExpr {
    pub x: Box<Expr>,
    pub lparen: Pos,
    pub typ: Option<Box<Expr>>,
    pub rparen: Pos,
}
impl ToValue for TypeAssertExpr {
    fn pos(&self) -> Pos {
        self.x.pos()
    }
    fn end(&self) -> Pos {
        Pos(self.rparen.0 + 1)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.TypeAssertExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("X", self.x.to_value(file)),
                ("Lparen", pos_value(file, self.lparen)),
                ("Type", opt_box(file, &self.typ)),
                ("Rparen", pos_value(file, self.rparen)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct CallExpr {
    pub fun: Box<Expr>,
    pub lparen: Pos,
    pub args: Vec<Expr>,
    pub ellipsis: Pos,
    pub rparen: Pos,
}
impl ToValue for CallExpr {
    fn pos(&self) -> Pos {
        self.fun.pos()
    }
    fn end(&self) -> Pos {
        Pos(self.rparen.0 + 1)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.CallExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Fun", self.fun.to_value(file)),
                ("Lparen", pos_value(file, self.lparen)),
                ("Args", list(file, &self.args)),
                ("Ellipsis", pos_value(file, self.ellipsis)),
                ("Rparen", pos_value(file, self.rparen)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct StarExpr {
    pub star: Pos,
    pub x: Box<Expr>,
}
impl ToValue for StarExpr {
    fn pos(&self) -> Pos {
        self.star
    }
    fn end(&self) -> Pos {
        self.x.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.StarExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Star", pos_value(file, self.star)),
                ("X", self.x.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct UnaryExpr {
    pub op_pos: Pos,
    pub op: Token,
    pub x: Box<Expr>,
}
impl ToValue for UnaryExpr {
    fn pos(&self) -> Pos {
        self.op_pos
    }
    fn end(&self) -> Pos {
        self.x.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.UnaryExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("OpPos", pos_value(file, self.op_pos)),
                ("Op", tok_value(self.op)),
                ("X", self.x.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct BinaryExpr {
    pub x: Box<Expr>,
    pub op_pos: Pos,
    pub op: Token,
    pub y: Box<Expr>,
}
impl ToValue for BinaryExpr {
    fn pos(&self) -> Pos {
        self.x.pos()
    }
    fn end(&self) -> Pos {
        self.y.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.BinaryExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("X", self.x.to_value(file)),
                ("OpPos", pos_value(file, self.op_pos)),
                ("Op", tok_value(self.op)),
                ("Y", self.y.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct KeyValueExpr {
    pub key: Box<Expr>,
    pub colon: Pos,
    pub value: Box<Expr>,
}
impl ToValue for KeyValueExpr {
    fn pos(&self) -> Pos {
        self.key.pos()
    }
    fn end(&self) -> Pos {
        self.value.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.KeyValueExpr",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Key", self.key.to_value(file)),
                ("Colon", pos_value(file, self.colon)),
                ("Value", self.value.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct ArrayType {
    pub lbrack: Pos,
    pub len: Option<Box<Expr>>,
    pub elt: Box<Expr>,
}
impl ToValue for ArrayType {
    fn pos(&self) -> Pos {
        self.lbrack
    }
    fn end(&self) -> Pos {
        self.elt.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.ArrayType",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Lbrack", pos_value(file, self.lbrack)),
                ("Len", opt_box(file, &self.len)),
                ("Elt", self.elt.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct StructType {
    pub struct_pos: Pos,
    pub fields: FieldList,
    pub incomplete: bool,
}
impl ToValue for StructType {
    fn pos(&self) -> Pos {
        self.struct_pos
    }
    fn end(&self) -> Pos {
        self.fields.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.StructType",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Struct", pos_value(file, self.struct_pos)),
                ("Fields", self.fields.to_value(file)),
                ("Incomplete", Value::Bool(self.incomplete)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct FuncType {
    pub func: Pos,
    pub type_params: Option<FieldList>,
    pub params: Option<FieldList>,
    pub results: Option<FieldList>,
}
impl ToValue for FuncType {
    fn pos(&self) -> Pos {
        if self.func.is_valid() || self.params.is_none() {
            self.func
        } else {
            self.params.as_ref().map(FieldList::pos).unwrap_or(NO_POS)
        }
    }
    fn end(&self) -> Pos {
        if let Some(results) = &self.results {
            results.end()
        } else {
            self.params.as_ref().map(FieldList::end).unwrap_or(NO_POS)
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.FuncType",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Func", pos_value(file, self.func)),
                ("TypeParams", opt(file, &self.type_params)),
                ("Params", opt(file, &self.params)),
                ("Results", opt(file, &self.results)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct InterfaceType {
    pub interface: Pos,
    pub methods: FieldList,
    pub incomplete: bool,
}
impl ToValue for InterfaceType {
    fn pos(&self) -> Pos {
        self.interface
    }
    fn end(&self) -> Pos {
        self.methods.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.InterfaceType",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Interface", pos_value(file, self.interface)),
                ("Methods", self.methods.to_value(file)),
                ("Incomplete", Value::Bool(self.incomplete)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct MapType {
    pub map: Pos,
    pub key: Box<Expr>,
    pub value: Box<Expr>,
}
impl ToValue for MapType {
    fn pos(&self) -> Pos {
        self.map
    }
    fn end(&self) -> Pos {
        self.value.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.MapType",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Map", pos_value(file, self.map)),
                ("Key", self.key.to_value(file)),
                ("Value", self.value.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct ChanType {
    pub begin: Pos,
    pub arrow: Pos,
    pub dir: i32,
    pub value: Box<Expr>,
}
impl ToValue for ChanType {
    fn pos(&self) -> Pos {
        self.begin
    }
    fn end(&self) -> Pos {
        self.value.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.ChanType",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Begin", pos_value(file, self.begin)),
                ("Arrow", pos_value(file, self.arrow)),
                ("Dir", Value::Number(self.dir.into())),
                ("Value", self.value.to_value(file)),
            ],
        )
    }
}

// ----------------------------------------------------------------------------
// Statements

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub enum Stmt {
    Bad(BadStmt),
    Decl(DeclStmt),
    Empty(EmptyStmt),
    Labeled(Box<LabeledStmt>),
    Expr(ExprStmt),
    Send(SendStmt),
    IncDec(IncDecStmt),
    Assign(AssignStmt),
    Go(GoStmt),
    Defer(DeferStmt),
    Return(ReturnStmt),
    Branch(BranchStmt),
    Block(BlockStmt),
    If(Box<IfStmt>),
    CaseClause(CaseClause),
    Switch(Box<SwitchStmt>),
    TypeSwitch(Box<TypeSwitchStmt>),
    CommClause(Box<CommClause>),
    Select(SelectStmt),
    For(Box<ForStmt>),
    Range(Box<RangeStmt>),
}

macro_rules! stmt_dispatch {
    ($self:ident, $node:ident, $body:expr) => {
        match $self {
            Stmt::Bad($node) => $body,
            Stmt::Decl($node) => $body,
            Stmt::Empty($node) => $body,
            Stmt::Labeled($node) => $body,
            Stmt::Expr($node) => $body,
            Stmt::Send($node) => $body,
            Stmt::IncDec($node) => $body,
            Stmt::Assign($node) => $body,
            Stmt::Go($node) => $body,
            Stmt::Defer($node) => $body,
            Stmt::Return($node) => $body,
            Stmt::Branch($node) => $body,
            Stmt::Block($node) => $body,
            Stmt::If($node) => $body,
            Stmt::CaseClause($node) => $body,
            Stmt::Switch($node) => $body,
            Stmt::TypeSwitch($node) => $body,
            Stmt::CommClause($node) => $body,
            Stmt::Select($node) => $body,
            Stmt::For($node) => $body,
            Stmt::Range($node) => $body,
        }
    };
}

impl ToValue for Stmt {
    fn pos(&self) -> Pos {
        stmt_dispatch!(self, n, n.pos())
    }
    fn end(&self) -> Pos {
        stmt_dispatch!(self, n, n.end())
    }
    fn to_value(&self, file: &FileSet) -> Value {
        stmt_dispatch!(self, n, n.to_value(file))
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct BadStmt {
    pub from: Pos,
    pub to: Pos,
}
impl ToValue for BadStmt {
    fn pos(&self) -> Pos {
        self.from
    }
    fn end(&self) -> Pos {
        self.to
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.BadStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("From", pos_value(file, self.from)),
                ("To", pos_value(file, self.to)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct DeclStmt {
    pub decl: Box<Decl>,
}
impl ToValue for DeclStmt {
    fn pos(&self) -> Pos {
        self.decl.pos()
    }
    fn end(&self) -> Pos {
        self.decl.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.DeclStmt",
            file,
            self.pos(),
            self.end(),
            vec![("Decl", self.decl.to_value(file))],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct EmptyStmt {
    pub semicolon: Pos,
    pub implicit: bool,
}
impl ToValue for EmptyStmt {
    fn pos(&self) -> Pos {
        self.semicolon
    }
    fn end(&self) -> Pos {
        if self.implicit {
            self.semicolon
        } else {
            Pos(self.semicolon.0 + 1)
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.EmptyStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Semicolon", pos_value(file, self.semicolon)),
                ("Implicit", Value::Bool(self.implicit)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct LabeledStmt {
    pub label: Ident,
    pub colon: Pos,
    pub stmt: Stmt,
}
impl ToValue for LabeledStmt {
    fn pos(&self) -> Pos {
        self.label.pos()
    }
    fn end(&self) -> Pos {
        self.stmt.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.LabeledStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Label", self.label.to_value(file)),
                ("Colon", pos_value(file, self.colon)),
                ("Stmt", self.stmt.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct ExprStmt {
    pub x: Box<Expr>,
}
impl ToValue for ExprStmt {
    fn pos(&self) -> Pos {
        self.x.pos()
    }
    fn end(&self) -> Pos {
        self.x.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.ExprStmt",
            file,
            self.pos(),
            self.end(),
            vec![("X", self.x.to_value(file))],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct SendStmt {
    pub chan: Box<Expr>,
    pub arrow: Pos,
    pub value: Box<Expr>,
}
impl ToValue for SendStmt {
    fn pos(&self) -> Pos {
        self.chan.pos()
    }
    fn end(&self) -> Pos {
        self.value.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.SendStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Chan", self.chan.to_value(file)),
                ("Arrow", pos_value(file, self.arrow)),
                ("Value", self.value.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct IncDecStmt {
    pub x: Box<Expr>,
    pub tok_pos: Pos,
    pub tok: Token,
}
impl ToValue for IncDecStmt {
    fn pos(&self) -> Pos {
        self.x.pos()
    }
    fn end(&self) -> Pos {
        Pos(self.tok_pos.0 + 2)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.IncDecStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("X", self.x.to_value(file)),
                ("TokPos", pos_value(file, self.tok_pos)),
                ("Tok", tok_value(self.tok)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct AssignStmt {
    pub lhs: Vec<Expr>,
    pub tok_pos: Pos,
    pub tok: Token,
    pub rhs: Vec<Expr>,
}
impl ToValue for AssignStmt {
    fn pos(&self) -> Pos {
        self.lhs.first().map(Expr::pos).unwrap_or(NO_POS)
    }
    fn end(&self) -> Pos {
        self.rhs.last().map(Expr::end).unwrap_or(NO_POS)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.AssignStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Lhs", list(file, &self.lhs)),
                ("TokPos", pos_value(file, self.tok_pos)),
                ("Tok", tok_value(self.tok)),
                ("Rhs", list(file, &self.rhs)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct GoStmt {
    pub go: Pos,
    pub call: CallExpr,
}
impl ToValue for GoStmt {
    fn pos(&self) -> Pos {
        self.go
    }
    fn end(&self) -> Pos {
        self.call.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.GoStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Go", pos_value(file, self.go)),
                ("Call", self.call.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct DeferStmt {
    pub defer: Pos,
    pub call: CallExpr,
}
impl ToValue for DeferStmt {
    fn pos(&self) -> Pos {
        self.defer
    }
    fn end(&self) -> Pos {
        self.call.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.DeferStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Defer", pos_value(file, self.defer)),
                ("Call", self.call.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct ReturnStmt {
    pub return_pos: Pos,
    pub results: Vec<Expr>,
}
impl ToValue for ReturnStmt {
    fn pos(&self) -> Pos {
        self.return_pos
    }
    fn end(&self) -> Pos {
        match self.results.last() {
            Some(last) => last.end(),
            None => Pos(self.return_pos.0 + 6),
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.ReturnStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Return", pos_value(file, self.return_pos)),
                ("Results", list(file, &self.results)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct BranchStmt {
    pub tok_pos: Pos,
    pub tok: Token,
    pub label: Option<Ident>,
}
impl ToValue for BranchStmt {
    fn pos(&self) -> Pos {
        self.tok_pos
    }
    fn end(&self) -> Pos {
        match &self.label {
            Some(label) => label.end(),
            None => Pos(self.tok_pos.0 + self.tok.as_str().len() as i32),
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.BranchStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("TokPos", pos_value(file, self.tok_pos)),
                ("Tok", tok_value(self.tok)),
                ("Label", opt(file, &self.label)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct BlockStmt {
    pub lbrace: Pos,
    pub list: Vec<Stmt>,
    pub rbrace: Pos,
}
impl ToValue for BlockStmt {
    fn pos(&self) -> Pos {
        self.lbrace
    }
    fn end(&self) -> Pos {
        if self.rbrace.is_valid() {
            Pos(self.rbrace.0 + 1)
        } else if let Some(last) = self.list.last() {
            last.end()
        } else {
            Pos(self.lbrace.0 + 1)
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.BlockStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Lbrace", pos_value(file, self.lbrace)),
                ("List", list(file, &self.list)),
                ("Rbrace", pos_value(file, self.rbrace)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct IfStmt {
    pub if_pos: Pos,
    pub init: Option<Stmt>,
    pub cond: Box<Expr>,
    pub body: BlockStmt,
    pub els: Option<Stmt>,
}
impl ToValue for IfStmt {
    fn pos(&self) -> Pos {
        self.if_pos
    }
    fn end(&self) -> Pos {
        match &self.els {
            Some(els) => els.end(),
            None => self.body.end(),
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.IfStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("If", pos_value(file, self.if_pos)),
                ("Init", opt(file, &self.init)),
                ("Cond", self.cond.to_value(file)),
                ("Body", self.body.to_value(file)),
                ("Else", opt(file, &self.els)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct CaseClause {
    pub case: Pos,
    pub list: Vec<Expr>,
    pub colon: Pos,
    pub body: Vec<Stmt>,
}
impl ToValue for CaseClause {
    fn pos(&self) -> Pos {
        self.case
    }
    fn end(&self) -> Pos {
        match self.body.last() {
            Some(last) => last.end(),
            None => Pos(self.colon.0 + 1),
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.CaseClause",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Case", pos_value(file, self.case)),
                ("List", list(file, &self.list)),
                ("Colon", pos_value(file, self.colon)),
                ("Body", list(file, &self.body)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct SwitchStmt {
    pub switch: Pos,
    pub init: Option<Stmt>,
    pub tag: Option<Box<Expr>>,
    pub body: BlockStmt,
}
impl ToValue for SwitchStmt {
    fn pos(&self) -> Pos {
        self.switch
    }
    fn end(&self) -> Pos {
        self.body.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.SwitchStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Switch", pos_value(file, self.switch)),
                ("Init", opt(file, &self.init)),
                ("Tag", opt_box(file, &self.tag)),
                ("Body", self.body.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct TypeSwitchStmt {
    pub switch: Pos,
    pub init: Option<Stmt>,
    pub assign: Stmt,
    pub body: BlockStmt,
}
impl ToValue for TypeSwitchStmt {
    fn pos(&self) -> Pos {
        self.switch
    }
    fn end(&self) -> Pos {
        self.body.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.TypeSwitchStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Switch", pos_value(file, self.switch)),
                ("Init", opt(file, &self.init)),
                ("Assign", self.assign.to_value(file)),
                ("Body", self.body.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct CommClause {
    pub case: Pos,
    pub comm: Option<Stmt>,
    pub colon: Pos,
    pub body: Vec<Stmt>,
}
impl ToValue for CommClause {
    fn pos(&self) -> Pos {
        self.case
    }
    fn end(&self) -> Pos {
        match self.body.last() {
            Some(last) => last.end(),
            None => Pos(self.colon.0 + 1),
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.CommClause",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Case", pos_value(file, self.case)),
                ("Comm", opt(file, &self.comm)),
                ("Colon", pos_value(file, self.colon)),
                ("Body", list(file, &self.body)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct SelectStmt {
    pub select: Pos,
    pub body: BlockStmt,
}
impl ToValue for SelectStmt {
    fn pos(&self) -> Pos {
        self.select
    }
    fn end(&self) -> Pos {
        self.body.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.SelectStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Select", pos_value(file, self.select)),
                ("Body", self.body.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct ForStmt {
    pub for_pos: Pos,
    pub init: Option<Stmt>,
    pub cond: Option<Box<Expr>>,
    pub post: Option<Stmt>,
    pub body: BlockStmt,
}
impl ToValue for ForStmt {
    fn pos(&self) -> Pos {
        self.for_pos
    }
    fn end(&self) -> Pos {
        self.body.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.ForStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("For", pos_value(file, self.for_pos)),
                ("Init", opt(file, &self.init)),
                ("Cond", opt_box(file, &self.cond)),
                ("Post", opt(file, &self.post)),
                ("Body", self.body.to_value(file)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct RangeStmt {
    pub for_pos: Pos,
    pub key: Option<Box<Expr>>,
    pub value: Option<Box<Expr>>,
    pub tok_pos: Pos,
    pub tok: Token,
    pub range: Pos,
    pub x: Box<Expr>,
    pub body: BlockStmt,
}
impl ToValue for RangeStmt {
    fn pos(&self) -> Pos {
        self.for_pos
    }
    fn end(&self) -> Pos {
        self.body.end()
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.RangeStmt",
            file,
            self.pos(),
            self.end(),
            vec![
                ("For", pos_value(file, self.for_pos)),
                ("Key", opt_box(file, &self.key)),
                ("Value", opt_box(file, &self.value)),
                ("TokPos", pos_value(file, self.tok_pos)),
                ("Tok", tok_value(self.tok)),
                ("Range", pos_value(file, self.range)),
                ("X", self.x.to_value(file)),
                ("Body", self.body.to_value(file)),
            ],
        )
    }
}

// ----------------------------------------------------------------------------
// Declarations

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub enum Decl {
    Bad(BadDecl),
    Gen(GenDecl),
    Func(FuncDecl),
}
impl ToValue for Decl {
    fn pos(&self) -> Pos {
        match self {
            Decl::Bad(d) => d.pos(),
            Decl::Gen(d) => d.pos(),
            Decl::Func(d) => d.pos(),
        }
    }
    fn end(&self) -> Pos {
        match self {
            Decl::Bad(d) => d.end(),
            Decl::Gen(d) => d.end(),
            Decl::Func(d) => d.end(),
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        match self {
            Decl::Bad(d) => d.to_value(file),
            Decl::Gen(d) => d.to_value(file),
            Decl::Func(d) => d.to_value(file),
        }
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct BadDecl {
    pub from: Pos,
    pub to: Pos,
}
impl ToValue for BadDecl {
    fn pos(&self) -> Pos {
        self.from
    }
    fn end(&self) -> Pos {
        self.to
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.BadDecl",
            file,
            self.pos(),
            self.end(),
            vec![
                ("From", pos_value(file, self.from)),
                ("To", pos_value(file, self.to)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct GenDecl {
    pub doc: Option<CommentGroup>,
    pub tok_pos: Pos,
    pub tok: Token,
    pub lparen: Pos,
    pub specs: Vec<Spec>,
    pub rparen: Pos,
}
impl ToValue for GenDecl {
    fn pos(&self) -> Pos {
        self.tok_pos
    }
    fn end(&self) -> Pos {
        if self.rparen.is_valid() {
            Pos(self.rparen.0 + 1)
        } else {
            self.specs.first().map(Spec::end).unwrap_or(NO_POS)
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.GenDecl",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Doc", opt(file, &self.doc)),
                ("TokPos", pos_value(file, self.tok_pos)),
                ("Tok", tok_value(self.tok)),
                ("Lparen", pos_value(file, self.lparen)),
                ("Specs", list(file, &self.specs)),
                ("Rparen", pos_value(file, self.rparen)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct FuncDecl {
    pub doc: Option<CommentGroup>,
    pub recv: Option<FieldList>,
    pub name: Ident,
    pub typ: FuncType,
    pub body: Option<BlockStmt>,
}
impl ToValue for FuncDecl {
    fn pos(&self) -> Pos {
        self.typ.pos()
    }
    fn end(&self) -> Pos {
        match &self.body {
            Some(body) => body.end(),
            None => self.typ.end(),
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.FuncDecl",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Doc", opt(file, &self.doc)),
                ("Recv", opt(file, &self.recv)),
                ("Name", self.name.to_value(file)),
                ("Type", self.typ.to_value(file)),
                ("Body", opt(file, &self.body)),
            ],
        )
    }
}

// ----------------------------------------------------------------------------
// Specs

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub enum Spec {
    Import(ImportSpec),
    Value(ValueSpec),
    Type(TypeSpec),
}
impl ToValue for Spec {
    fn pos(&self) -> Pos {
        match self {
            Spec::Import(s) => s.pos(),
            Spec::Value(s) => s.pos(),
            Spec::Type(s) => s.pos(),
        }
    }
    fn end(&self) -> Pos {
        match self {
            Spec::Import(s) => s.end(),
            Spec::Value(s) => s.end(),
            Spec::Type(s) => s.end(),
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        match self {
            Spec::Import(s) => s.to_value(file),
            Spec::Value(s) => s.to_value(file),
            Spec::Type(s) => s.to_value(file),
        }
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct ImportSpec {
    pub doc: Option<CommentGroup>,
    pub name: Option<Ident>,
    pub path: BasicLit,
    pub comment: Option<CommentGroup>,
    pub end_pos: Pos,
}
impl ToValue for ImportSpec {
    fn pos(&self) -> Pos {
        match &self.name {
            Some(name) => name.pos(),
            None => self.path.pos(),
        }
    }
    fn end(&self) -> Pos {
        if self.end_pos != NO_POS {
            self.end_pos
        } else {
            self.path.end()
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.ImportSpec",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Doc", opt(file, &self.doc)),
                ("Name", opt(file, &self.name)),
                ("Path", self.path.to_value(file)),
                ("Comment", opt(file, &self.comment)),
                ("EndPos", pos_value(file, self.end_pos)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct ValueSpec {
    pub doc: Option<CommentGroup>,
    pub names: Vec<Ident>,
    pub typ: Option<Box<Expr>>,
    pub values: Vec<Expr>,
    pub comment: Option<CommentGroup>,
}
impl ToValue for ValueSpec {
    fn pos(&self) -> Pos {
        self.names.first().map(Ident::pos).unwrap_or(NO_POS)
    }
    fn end(&self) -> Pos {
        if let Some(last) = self.values.last() {
            last.end()
        } else if let Some(typ) = &self.typ {
            typ.end()
        } else {
            self.names.last().map(Ident::end).unwrap_or(NO_POS)
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.ValueSpec",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Doc", opt(file, &self.doc)),
                ("Names", list(file, &self.names)),
                ("Type", opt_box(file, &self.typ)),
                ("Values", list(file, &self.values)),
                ("Comment", opt(file, &self.comment)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct TypeSpec {
    pub doc: Option<CommentGroup>,
    pub name: Ident,
    pub type_params: Option<FieldList>,
    pub assign: Pos,
    pub typ: Option<Box<Expr>>,
    pub comment: Option<CommentGroup>,
}
impl ToValue for TypeSpec {
    fn pos(&self) -> Pos {
        self.name.pos()
    }
    fn end(&self) -> Pos {
        self.typ.as_ref().map(|t| t.end()).unwrap_or(NO_POS)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.TypeSpec",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Doc", opt(file, &self.doc)),
                ("Name", self.name.to_value(file)),
                ("TypeParams", opt(file, &self.type_params)),
                ("Assign", pos_value(file, self.assign)),
                ("Type", opt_box(file, &self.typ)),
                ("Comment", opt(file, &self.comment)),
            ],
        )
    }
}

// ----------------------------------------------------------------------------
// Comments, fields, and the file node

// Comments are ignored by the structural firewall and never get a NodeId, so
// `EqIgnorePos`/`Visit` are hand-written as no-ops in `crate::visit` rather than
// derived (the derives would compare/visit the comment text).
#[derive(Debug, Clone, PartialEq)]
pub struct Comment {
    pub slash: Pos,
    pub text: String,
}
impl ToValue for Comment {
    fn pos(&self) -> Pos {
        self.slash
    }
    fn end(&self) -> Pos {
        Pos(self.slash.0 + self.text.len() as i32)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.Comment",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Slash", pos_value(file, self.slash)),
                ("Text", Value::String(self.text.clone())),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommentGroup {
    pub list: Vec<Comment>,
}
impl ToValue for CommentGroup {
    fn pos(&self) -> Pos {
        self.list.first().map(Comment::pos).unwrap_or(NO_POS)
    }
    fn end(&self) -> Pos {
        self.list.last().map(Comment::end).unwrap_or(NO_POS)
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.CommentGroup",
            file,
            self.pos(),
            self.end(),
            vec![("List", list(file, &self.list))],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct Field {
    pub doc: Option<CommentGroup>,
    pub names: Vec<Ident>,
    pub typ: Option<Expr>,
    pub tag: Option<BasicLit>,
    pub comment: Option<CommentGroup>,
}
impl ToValue for Field {
    fn pos(&self) -> Pos {
        if let Some(first) = self.names.first() {
            first.pos()
        } else if let Some(typ) = &self.typ {
            typ.pos()
        } else {
            NO_POS
        }
    }
    fn end(&self) -> Pos {
        if let Some(tag) = &self.tag {
            tag.end()
        } else if let Some(typ) = &self.typ {
            typ.end()
        } else if let Some(last) = self.names.last() {
            last.end()
        } else {
            NO_POS
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.Field",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Doc", opt(file, &self.doc)),
                ("Names", list(file, &self.names)),
                ("Type", opt(file, &self.typ)),
                ("Tag", opt(file, &self.tag)),
                ("Comment", opt(file, &self.comment)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct FieldList {
    pub opening: Pos,
    pub list: Vec<Field>,
    pub closing: Pos,
}
impl ToValue for FieldList {
    fn pos(&self) -> Pos {
        if self.opening.is_valid() {
            self.opening
        } else {
            self.list.first().map(Field::pos).unwrap_or(NO_POS)
        }
    }
    fn end(&self) -> Pos {
        if self.closing.is_valid() {
            Pos(self.closing.0 + 1)
        } else {
            self.list.last().map(Field::end).unwrap_or(NO_POS)
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.FieldList",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Opening", pos_value(file, self.opening)),
                ("List", list(file, &self.list)),
                ("Closing", pos_value(file, self.closing)),
            ],
        )
    }
}

#[derive(Debug, Clone, PartialEq, EqIgnorePos, Visit)]
pub struct GoFile {
    pub doc: Option<CommentGroup>,
    pub package: Pos,
    pub name: Ident,
    pub decls: Vec<Decl>,
    pub file_start: Pos,
    pub file_end: Pos,
    pub imports: Vec<ImportSpec>,
    pub go_version: String,
    pub comments: Vec<CommentGroup>,
}
impl ToValue for GoFile {
    fn pos(&self) -> Pos {
        self.package
    }
    fn end(&self) -> Pos {
        match self.decls.last() {
            Some(last) => last.end(),
            None => self.name.end(),
        }
    }
    fn to_value(&self, file: &FileSet) -> Value {
        node(
            "*go/ast.File",
            file,
            self.pos(),
            self.end(),
            vec![
                ("Doc", opt(file, &self.doc)),
                ("Package", pos_value(file, self.package)),
                ("Name", self.name.to_value(file)),
                ("Decls", list(file, &self.decls)),
                ("FileStart", pos_value(file, self.file_start)),
                ("FileEnd", pos_value(file, self.file_end)),
                ("Imports", list(file, &self.imports)),
                ("GoVersion", Value::String(self.go_version.clone())),
                ("Comments", list(file, &self.comments)),
            ],
        )
    }
}

/// Strip enclosing `ParenExpr` layers, mirroring `ast.Unparen`.
pub fn unparen(mut e: &Expr) -> &Expr {
    while let Expr::Paren(p) = e {
        e = &p.x;
    }
    e
}
