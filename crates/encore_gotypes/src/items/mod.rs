//! The item tree: a file's package-level declarations, span-free and body-free.
//!
//! Five queries over one parse, each giving one kind of change its own
//! dependency edge:
//!
//! - [`item_tree`] — the *semantic* view: every package-level declaration
//!   lowered to [`DeclSyntax`]. Contains **no statements and no positions**,
//!   so it backdates on body, whitespace and comment edits. Everything the
//!   type layer reads comes from here.
//! - [`positions`] — the *positional* view: each declaration's ranges, as
//!   file-local byte offsets. Cheap, re-runs on every edit, keeps ranges live.
//! - [`doc_index`] — the *documentary* view: each declaration's doc text,
//!   and [`field_doc_index`] its struct fields' doc text.
//! - [`pragma_index`] — the `//x:y` pragma lines alone. Split from the doc
//!   text so that adding `//encore:api` re-runs directive discovery without
//!   re-running the lowering, while a doc-prose edit re-runs neither
//!   discovery nor the lowering — only doc-reading consumers.
//!
//! All views are joined by [`DefKey`], which is span-free and index-free:
//! `(kind, receiver, name, disambiguator)`. Identity by name is what survives
//! edits — a positional index would shift whenever an earlier declaration
//! changed shape.
//!
//! Nothing in the *output* types here can carry a position: [`DeclSyntax`]
//! and everything under it hold only names, shapes and literal text. Ranges
//! exist solely in [`DeclRanges`], produced by the walker for the positional
//! view. The property tests pin this: perturbing whitespace, comments, or a
//! function body must leave `item_tree` equal.

mod lower;

use std::sync::Arc;

use encore_goparser::flat::{Ast, ExprId};

use crate::file::{GoFile, parse, structure};

/// A file-local byte range: `start..end` offsets into the file's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, salsa::Update)]
pub struct Range {
    pub start: u32,
    pub end: u32,
}

impl Range {
    pub fn new(start: u32, end: u32) -> Self {
        Range { start, end }
    }
}

/// What kind of package-level declaration a name is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, salsa::Update)]
pub enum DefKind {
    Const,
    Var,
    Type,
    Func,
    /// A method. Not a package-scope name — it belongs to its receiver's
    /// type — but carried in the item tree because method sets are built
    /// from it.
    Method,
}

/// The span-free identity of one declaration within its file (and, combined
/// with a package, within the program).
///
/// `receiver` is the method's receiver *type name* (`Foo` for both `Foo` and
/// `*Foo`), empty for everything else — `(*Foo).Get` and `(*Bar).Get` are
/// different keys. `disambiguator` separates illegal redeclarations of the
/// same name so they do not silently merge.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, salsa::Update)]
pub struct DefKey {
    pub kind: DefKind,
    pub receiver: Arc<str>,
    pub name: Arc<str>,
    pub disambiguator: u32,
}

// ---------------------------------------------------------------------------
// The span-free declaration syntax
// ---------------------------------------------------------------------------

/// The span-free lowering of one declaration: everything the type layer needs
/// to answer questions about it, and nothing that changes when a function
/// body, a comment, or whitespace does.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub enum DeclSyntax {
    Type(TypeSyntax),
    Func(FuncSyntax),
    Var(VarSyntax),
    Const(ConstSyntax),
}

/// `type Name[params] = rhs` or `type Name[params] rhs`.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct TypeSyntax {
    pub type_params: Vec<TypeParamSyntax>,
    /// `type A = B` (an alias) versus `type A B` (a definition). Only the
    /// `underlying` query follows aliases, which is what keeps alias cycles
    /// localized to one query.
    pub is_alias: bool,
    pub rhs: TyExpr,
}

/// A function or method declaration's signature-level syntax. No body.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct FuncSyntax {
    /// The receiver, for a method.
    pub receiver: Option<ReceiverSyntax>,
    pub type_params: Vec<TypeParamSyntax>,
    pub sig: SignatureSyntax,
}

/// A method's receiver: `(s *Service)` → name `s`, type `Service`, pointer.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct ReceiverSyntax {
    /// The bound name (`s`), if any.
    pub name: Option<Arc<str>>,
    /// The receiver's *type name* — `Service` for `*Service`, `List[T]`, or
    /// `(Service)`.
    pub type_name: Arc<str>,
    pub pointer: bool,
    /// Receiver type parameters, as declared: `func (l *List[T]) …` → `[T]`.
    pub type_params: Vec<Arc<str>>,
}

/// One `var` name: its declared type, if written. Initializer expressions are
/// deliberately not lowered — with no expression inference, a `var` without a
/// declared type has no known type, and initializers otherwise contain
/// arbitrary (body-like) expressions that would leak edits into the tree.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct VarSyntax {
    pub ty: Option<TyExpr>,
}

/// One `const` name: its declared type, its (possibly inherited) initializer
/// expression, and its iota index within the enclosing group.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct ConstSyntax {
    pub ty: Option<TyExpr>,
    /// The initializer for *this* name. A spec that omits its values inherits
    /// the previous spec's, per Go's const-group rule; the inheritance is
    /// resolved here so evaluation needs only this expression plus `iota`.
    pub expr: Option<ConstExpr>,
    /// The spec's index within its `const (...)` group — the value of `iota`.
    pub iota: u32,
}

/// One type parameter: `T` in `type List[T any] …`. The constraint is not
/// carried — nothing without interface satisfaction checking can use it.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct TypeParamSyntax {
    pub name: Arc<str>,
}

/// A signature: parameters and results, multi-name groups flattened so each
/// entry is one name (or one anonymous slot).
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct SignatureSyntax {
    pub params: Vec<ParamSyntax>,
    pub results: Vec<ParamSyntax>,
    /// Whether the last parameter is `...T` (its `ty` is then the element
    /// type, not a slice).
    pub variadic: bool,
}

/// One parameter or result.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct ParamSyntax {
    pub name: Option<Arc<str>>,
    pub ty: TyExpr,
}

/// One struct field, multi-name fields flattened. An embedded field has
/// `name: None`; its promoted name is derived from the type when fields are
/// resolved.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct FieldSyntax {
    pub name: Option<Arc<str>>,
    pub ty: TyExpr,
    /// The struct tag's text, unquoted but otherwise unparsed — interpreting
    /// it is the consumer's job.
    pub tag: Option<Arc<str>>,
}

/// An interface's syntax: its named methods and what it embeds. Constraint
/// unions (`int | string`) are recorded as [`TyExpr::Invalid`] embeds — they
/// only matter to interface satisfaction, which this crate does not do.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct InterfaceSyntax {
    pub methods: Vec<(Arc<str>, SignatureSyntax)>,
    pub embeds: Vec<TyExpr>,
}

/// A span-free Go type expression, as written.
///
/// This is *syntax*, not a resolved type: `Name("Foo")` means "whatever `Foo`
/// resolves to in the file this was written in". Resolution happens against a
/// file's scope, later.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub enum TyExpr {
    /// A bare name: a type parameter, a predeclared type, or a package-scope
    /// declaration.
    Name(Arc<str>),
    /// A qualified name: `pkg.Type`, resolved through the file's imports.
    Qualified {
        pkg: Arc<str>,
        name: Arc<str>,
    },
    Pointer(Box<TyExpr>),
    Slice(Box<TyExpr>),
    /// `[len]T`. The length is a constant expression, evaluated on demand —
    /// `[maxItems]T` keeps its declared length.
    Array {
        len: Box<ConstExpr>,
        elem: Box<TyExpr>,
    },
    Map {
        key: Box<TyExpr>,
        value: Box<TyExpr>,
    },
    /// A channel. Direction is dropped: nothing serializable travels one.
    Chan(Box<TyExpr>),
    Func(Box<SignatureSyntax>),
    Struct(Vec<FieldSyntax>),
    Interface(Box<InterfaceSyntax>),
    /// A generic instantiation: `Base[A, B]`.
    Instantiate {
        base: Box<TyExpr>,
        args: Vec<TyExpr>,
    },
    /// A type expression this crate cannot model (or a `BadExpr`). A value,
    /// not an error, so one unmodellable field does not discard its struct.
    Invalid,
}

/// A span-free constant expression, as written. Evaluated on demand by the
/// constant layer; kept as syntax here so the item tree stays a pure lowering.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub enum ConstExpr {
    /// A literal, with its kind and exact source text (radix prefixes and `_`
    /// separators preserved).
    Lit {
        kind: LitKind,
        text: Arc<str>,
    },
    /// A bare name: `iota`, `true`, another constant in this package, …
    Name(Arc<str>),
    /// `pkg.Name`, resolved through the file's imports.
    Qualified {
        pkg: Arc<str>,
        name: Arc<str>,
    },
    Unary {
        op: Arc<str>,
        expr: Box<ConstExpr>,
    },
    Binary {
        op: Arc<str>,
        lhs: Box<ConstExpr>,
        rhs: Box<ConstExpr>,
    },
    /// A call: a conversion (`time.Duration(x)`), or a const-valid builtin
    /// (`len("x")`). Which it is gets decided at evaluation.
    Call {
        fun: Box<ConstExpr>,
        args: Vec<ConstExpr>,
    },
    /// An expression constant evaluation will never handle.
    Unknown,
}

/// The kind of a literal in a [`ConstExpr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::Update)]
pub enum LitKind {
    Int,
    Float,
    Imag,
    Rune,
    String,
}

// ---------------------------------------------------------------------------
// The queries
// ---------------------------------------------------------------------------

/// A file's package-level declarations, span-free and body-free.
#[derive(Debug, Clone, Default, PartialEq, Eq, salsa::Update)]
pub struct ItemTree {
    /// The declarations, in source order, keyed for joining with
    /// [`positions`] and [`doc_index`].
    pub decls: Vec<(DefKey, Arc<DeclSyntax>)>,
}

/// The semantic view of a file's declarations.
///
/// Fed by [`structure`], so a cosmetic edit never reaches it; contains no
/// bodies, so a body edit re-runs it but its output compares equal and
/// **backdates** — nothing semantic downstream re-runs.
#[salsa::tracked(returns(ref))]
pub fn item_tree<'db>(db: &'db dyn salsa::Database, f: GoFile<'db>) -> ItemTree {
    let Some(file) = structure(db, f) else {
        return ItemTree::default();
    };
    ItemTree {
        decls: lower::walk(&file.0)
            .map(|decl| {
                let syntax = Arc::new(lower::lower_decl(&file.0, &decl));
                (decl.key, syntax)
            })
            .collect(),
    }
}

/// One declaration's current ranges, as file-local byte offsets.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct DeclRanges {
    /// The whole declaration.
    pub full: Range,
    /// The declared name — what a name-level diagnostic underlines.
    pub name: Range,
}

/// The positional view: every declaration's current ranges, joined to the
/// semantic view by [`DefKey`]. Reads the always-fresh [`parse`], so ranges
/// are live on every edit; nothing semantic depends on it.
#[salsa::tracked(returns(ref))]
pub fn positions<'db>(db: &'db dyn salsa::Database, f: GoFile<'db>) -> Vec<(DefKey, DeclRanges)> {
    let Some(file) = parse(db, f).file else {
        return Vec::new();
    };
    lower::walk(&file)
        .map(|decl| (decl.key.clone(), decl.ranges))
        .collect()
}

/// The documentary view: every declaration's doc comment text (markers
/// stripped, lines joined with `\n`, pragma lines included — consumers that
/// parse directives out of doc text expect the whole comment). Reads the
/// always-fresh [`parse`] (comments are outside [`structure`]'s equality),
/// re-runs on every edit, and backdates when no doc changed.
#[salsa::tracked(returns(ref))]
pub fn doc_index<'db>(
    db: &'db dyn salsa::Database,
    f: GoFile<'db>,
) -> Vec<(DefKey, Option<Arc<str>>)> {
    let Some(file) = parse(db, f).file else {
        return Vec::new();
    };
    lower::walk(&file)
        .map(|decl| {
            let doc = lower::doc_entry(&file, &decl).doc;
            (decl.key, doc)
        })
        .collect()
}

/// The field documentation view: the doc comment of each field a type
/// declaration's struct literal declares, in the order of its fields (see
/// [`crate::ty::own_fields`]), for the declarations that have any. Like
/// [`doc_index`], it reads the always-fresh [`parse`] and backdates when no
/// field's doc changed.
#[salsa::tracked(returns(ref))]
pub fn field_doc_index<'db>(
    db: &'db dyn salsa::Database,
    f: GoFile<'db>,
) -> Vec<(DefKey, Vec<Option<Arc<str>>>)> {
    let Some(file) = parse(db, f).file else {
        return Vec::new();
    };
    lower::walk(&file)
        .filter_map(|decl| {
            let docs = lower::field_docs(&file, &decl);
            docs.iter().any(Option::is_some).then_some((decl.key, docs))
        })
        .collect()
}

/// The pragma view: every declaration's `//x:y` pragma lines (`//` stripped).
///
/// A separate query from [`doc_index`] deliberately: a declaration whose
/// pragmas changed is a declaration whose *meaning* changed for any
/// pragma-reading consumer, while a doc-prose edit is not — splitting them
/// gives each its own dependency edge, so editing a doc comment does not
/// re-run directive discovery and adding `//encore:api` does not re-run
/// doc-reading consumers' unrelated work.
#[salsa::tracked(returns(ref))]
pub fn pragma_index<'db>(
    db: &'db dyn salsa::Database,
    f: GoFile<'db>,
) -> Vec<(DefKey, Vec<Arc<str>>)> {
    let Some(file) = parse(db, f).file else {
        return Vec::new();
    };
    lower::walk(&file)
        .map(|decl| {
            let pragmas = lower::doc_entry(&file, &decl).pragmas;
            (decl.key, pragmas)
        })
        .collect()
}

/// Lowers a type expression of `ast` into span-free [`TyExpr`] syntax — for
/// consumers that extracted type syntax themselves (an explicit type
/// argument at a constructor call) and want it resolved through
/// [`crate::ty::lower_type_expr_in`].
pub fn lower_go_type_expr(ast: &Ast, expr: ExprId) -> TyExpr {
    lower::lower_ty(ast, expr)
}

/// Lowers an expression of `ast` into span-free [`ConstExpr`] syntax — for
/// consumers evaluating explicit constant syntax (a config field) through
/// [`crate::consts::eval_in`].
pub fn lower_go_const_expr(ast: &Ast, expr: ExprId) -> ConstExpr {
    lower::lower_const(ast, expr)
}

/// One declaration's documentation and pragmas, as the lowering extracts
/// them; projected into [`doc_index`] and [`pragma_index`].
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct DocEntry {
    pub doc: Option<Arc<str>>,
    pub pragmas: Vec<Arc<str>>,
}
