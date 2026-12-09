//! Structural equality that ignores positions and comments: the flat tree's
//! [`crate::visit::EqIgnorePos`], behind the salsa "structure" firewalls.
//!
//! The parser creates nodes in an order that depends only on the token
//! sequence, never on positions or comments. So two trees are equal
//! ignoring positions exactly when their arenas are equal element by
//! element, with positions skipped, text compared by content, and comment
//! references (`doc`, `comment`) skipped. That makes the comparison a linear
//! scan, with no recursion.

use super::*;

/// Equality ignoring positions and comments, between nodes of two trees.
pub(super) trait Same {
    fn same(&self, a: &Ast, other: &Self, b: &Ast) -> bool;

    /// Whether the type is left out of the comparison altogether, so that
    /// even its presence (`Some` against `None`) is no difference.
    fn ignored() -> bool {
        false
    }
}

macro_rules! same_by_eq {
    ($($t:ty),*) => {$(
        impl Same for $t {
            fn same(&self, _: &Ast, other: &Self, _: &Ast) -> bool {
                self == other
            }
        }
    )*};
}

same_by_eq!(
    Token,
    bool,
    i32,
    ExprId,
    StmtId,
    BlockId,
    DeclId,
    SpecId,
    FieldId,
    FieldListId,
    List<ExprId>,
    List<StmtId>,
    List<DeclId>,
    List<SpecId>,
    List<FieldId>,
    List<Ident>,
    List<Comment>
);

impl Same for Pos {
    fn same(&self, _: &Ast, _: &Self, _: &Ast) -> bool {
        true
    }
}

/// Comments are not structure: a doc going from absent to present is no
/// structural change.
impl Same for CommentGroupId {
    fn same(&self, _: &Ast, _: &Self, _: &Ast) -> bool {
        true
    }

    fn ignored() -> bool {
        true
    }
}

impl Same for Text {
    fn same(&self, a: &Ast, other: &Self, b: &Ast) -> bool {
        a.str(*self) == b.str(*other)
    }
}

impl<T: Same> Same for Option<T> {
    fn same(&self, a: &Ast, other: &Self, b: &Ast) -> bool {
        if T::ignored() {
            return true;
        }
        match (self, other) {
            (Some(x), Some(y)) => x.same(a, y, b),
            (None, None) => true,
            _ => false,
        }
    }
}

macro_rules! same_enum {
    ($t:ident { $($variant:ident),* $(,)? }) => {
        impl Same for $t {
            fn same(&self, a: &Ast, other: &Self, b: &Ast) -> bool {
                match (self, other) {
                    $(($t::$variant(x), $t::$variant(y)) => x.same(a, y, b),)*
                    _ => false,
                }
            }
        }
    };
}

same_enum!(Expr {
    Bad,
    Ident,
    Ellipsis,
    BasicLit,
    FuncLit,
    CompositeLit,
    Paren,
    Selector,
    Index,
    IndexList,
    Slice,
    TypeAssert,
    Call,
    Star,
    Unary,
    Binary,
    KeyValue,
    Array,
    Struct,
    Func,
    Interface,
    Map,
    Chan,
});
same_enum!(Stmt {
    Bad,
    Decl,
    Empty,
    Labeled,
    Expr,
    Send,
    IncDec,
    Assign,
    Go,
    Defer,
    Return,
    Branch,
    Block,
    If,
    CaseClause,
    Switch,
    TypeSwitch,
    CommClause,
    Select,
    For,
    Range,
});
same_enum!(Decl { Bad, Gen, Func });
same_enum!(Spec {
    Import,
    Value,
    Type
});

fn same_all<T: Same>(a: &Ast, xs: &[T], b: &Ast, ys: &[T]) -> bool {
    xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| x.same(a, y, b))
}

impl Ast {
    /// Whether the two trees are the same tree, positions and comments
    /// aside: what `goast`'s `EqIgnorePos` says of the files they stand for.
    pub fn eq_ignore_pos(&self, other: &Ast) -> bool {
        let (a, b) = (self, other);
        a.file.name.same(a, &b.file.name, b)
            && a.file.decls == b.file.decls
            && a.file.imports == b.file.imports
            && a.file.go_version == b.file.go_version
            && a.expr_items == b.expr_items
            && a.stmt_items == b.stmt_items
            && a.decl_items == b.decl_items
            && a.spec_items == b.spec_items
            && a.field_items == b.field_items
            && same_all(a, &a.ident_items, b, &b.ident_items)
            && same_all(a, &a.exprs, b, &b.exprs)
            && same_all(a, &a.stmts, b, &b.stmts)
            && same_all(a, &a.blocks, b, &b.blocks)
            && same_all(a, &a.decls, b, &b.decls)
            && same_all(a, &a.specs, b, &b.specs)
            && same_all(a, &a.fields, b, &b.fields)
            && same_all(a, &a.field_lists, b, &b.field_lists)
    }
}
