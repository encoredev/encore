//! Typed traversal and structural equality for the Go AST ([`crate::goast`]).
//!
//! This is the Go counterpart of the swc machinery the TypeScript frontend uses
//! (`Visit`/`VisitAstPath` and `EqIgnoreSpan`), implemented over our own typed
//! nodes rather than a JSON tree:
//!
//! * [`EqIgnorePos`] — structural equality that ignores source positions and
//!   comments. Derived on every node ([`encore_goparser_derive::EqIgnorePos`]);
//!   the leaf impls here make `Pos` and comment nodes always-equal so they drop
//!   out of the comparison. This is the equality behind the salsa "structure"
//!   firewall.
//! * [`Visit`] / [`VisitWith`] — a path-aware pre-order walk. The derive
//!   ([`encore_goparser_derive::Visit`]) calls [`Visit::visit`] on every node and
//!   pushes a `(node, edge)` [`Frame`] as it descends, so a visitor can inspect
//!   its ancestors via the [`AstNodePath`].
//!
//! [`NodeRef`] is a `Copy` borrow handle naming any node kind — the thing the
//! visitor receives. It is a thin typed view over the real nodes (not a JSON
//! view): each variant just borrows the corresponding [`crate::goast`] struct.

use crate::goast::{self, ToValue};
use crate::token::{Pos, Token};

/// Structural equality that ignores source positions and comments — the Go
/// analogue of swc's `EqIgnoreSpan`. Two nodes are `eq_ignore_pos`-equal exactly
/// when they have the same shape regardless of where they sit in the file or what
/// comments surround them, which is what lets a whitespace/comment-only edit
/// backdate the structural salsa query.
pub trait EqIgnorePos {
    fn eq_ignore_pos(&self, other: &Self) -> bool;
}

// Leaves. `Pos` and comment nodes are *ignored* (always equal); the genuine
// scalars compare by value.
impl EqIgnorePos for Pos {
    fn eq_ignore_pos(&self, _: &Self) -> bool {
        true
    }
}
impl EqIgnorePos for goast::Comment {
    fn eq_ignore_pos(&self, _: &Self) -> bool {
        true
    }
}
impl EqIgnorePos for goast::CommentGroup {
    fn eq_ignore_pos(&self, _: &Self) -> bool {
        true
    }
}
impl EqIgnorePos for Token {
    fn eq_ignore_pos(&self, other: &Self) -> bool {
        self == other
    }
}
impl EqIgnorePos for String {
    fn eq_ignore_pos(&self, other: &Self) -> bool {
        self == other
    }
}
impl EqIgnorePos for bool {
    fn eq_ignore_pos(&self, other: &Self) -> bool {
        self == other
    }
}
impl EqIgnorePos for i32 {
    fn eq_ignore_pos(&self, other: &Self) -> bool {
        self == other
    }
}

// Containers forward to their elements.
impl<T: EqIgnorePos> EqIgnorePos for Box<T> {
    fn eq_ignore_pos(&self, other: &Self) -> bool {
        (**self).eq_ignore_pos(other)
    }
}
impl<T: EqIgnorePos> EqIgnorePos for Option<T> {
    fn eq_ignore_pos(&self, other: &Self) -> bool {
        match (self, other) {
            (Some(a), Some(b)) => a.eq_ignore_pos(b),
            (None, None) => true,
            _ => false,
        }
    }
}
impl<T: EqIgnorePos> EqIgnorePos for Vec<T> {
    fn eq_ignore_pos(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().zip(other).all(|(a, b)| a.eq_ignore_pos(b))
    }
}

/// What a visitor decides after seeing a node.
pub enum VisitControl {
    /// Recurse into the node's children.
    Continue,
    /// Do not recurse into this node's children.
    SkipChildren,
}

/// A pre-order visitor over the typed Go AST. [`visit`](Visit::visit) is called
/// for every node, with the chain of ancestors in `path`.
pub trait Visit: Sized {
    fn visit(&mut self, node: NodeRef<'_>, path: &AstNodePath<'_>) -> VisitControl;
}

/// How a parent node reaches a child: a named field, or an index into a
/// `Vec`-typed field.
#[derive(Clone, Copy, Debug)]
pub enum Edge {
    Field(&'static str),
    Index(&'static str, usize),
}

impl Edge {
    /// The field name this edge descends through.
    pub fn field(self) -> &'static str {
        match self {
            Edge::Field(f) | Edge::Index(f, _) => f,
        }
    }
    /// The element index, for an edge into a `Vec` field.
    pub fn index(self) -> Option<usize> {
        match self {
            Edge::Index(_, i) => Some(i),
            Edge::Field(_) => None,
        }
    }
}

/// One ancestor on the path to the node being visited: the ancestor node and the
/// [`Edge`] leading from it toward the visited node.
#[derive(Clone, Copy)]
pub struct Frame<'a> {
    pub node: NodeRef<'a>,
    pub edge: Edge,
}

/// The chain of ancestors of the node currently being visited, outermost first.
/// The last frame is the immediate parent and the edge it used to reach the
/// current node.
#[derive(Default)]
pub struct AstNodePath<'a> {
    frames: Vec<Frame<'a>>,
}

impl<'a> AstNodePath<'a> {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn push(&mut self, frame: Frame<'a>) {
        self.frames.push(frame);
    }
    pub fn pop(&mut self) {
        self.frames.pop();
    }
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

/// How a node recurses into its children during a [`Visit`] walk. Derived for
/// every node ([`encore_goparser_derive::Visit`]); the no-op leaf impls and the
/// forwarding container impls below let the derive treat every field uniformly.
pub trait VisitWith {
    fn visit_with<'a, V: Visit>(&'a self, v: &mut V, path: &mut AstNodePath<'a>);
}

// Leaves and comment nodes carry no addressable children: visiting them is a
// no-op (comments are deliberately not part of the walked tree, mirroring the
// id/structure scheme).
macro_rules! visit_noop {
    ($($t:ty),+ $(,)?) => {
        $(impl VisitWith for $t {
            fn visit_with<'a, V: Visit>(&'a self, _v: &mut V, _path: &mut AstNodePath<'a>) {}
        })+
    };
}
visit_noop!(
    Pos,
    Token,
    String,
    bool,
    i32,
    goast::Comment,
    goast::CommentGroup
);

impl<T: VisitWith> VisitWith for Box<T> {
    fn visit_with<'a, V: Visit>(&'a self, v: &mut V, path: &mut AstNodePath<'a>) {
        (**self).visit_with(v, path);
    }
}
impl<T: VisitWith> VisitWith for Option<T> {
    fn visit_with<'a, V: Visit>(&'a self, v: &mut V, path: &mut AstNodePath<'a>) {
        if let Some(inner) = self {
            inner.visit_with(v, path);
        }
    }
}

/// A `Copy` typed handle to any addressable Go AST node — what the visitor sees.
/// Each variant borrows the corresponding [`crate::goast`] node; comments are not
/// addressable, so there is no variant for them.
macro_rules! node_ref {
    ($($variant:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug)]
        pub enum NodeRef<'a> {
            $( $variant(&'a goast::$variant), )+
        }

        impl NodeRef<'_> {
            /// The node's start position.
            pub fn pos(self) -> Pos {
                match self { $( NodeRef::$variant(n) => ToValue::pos(n), )+ }
            }
            /// The node's end position.
            pub fn end(self) -> Pos {
                match self { $( NodeRef::$variant(n) => ToValue::end(n), )+ }
            }
        }
    };
}

node_ref!(
    BadExpr,
    Ident,
    Ellipsis,
    BasicLit,
    FuncLit,
    CompositeLit,
    ParenExpr,
    SelectorExpr,
    IndexExpr,
    IndexListExpr,
    SliceExpr,
    TypeAssertExpr,
    CallExpr,
    StarExpr,
    UnaryExpr,
    BinaryExpr,
    KeyValueExpr,
    ArrayType,
    StructType,
    FuncType,
    InterfaceType,
    MapType,
    ChanType,
    BadStmt,
    DeclStmt,
    EmptyStmt,
    LabeledStmt,
    ExprStmt,
    SendStmt,
    IncDecStmt,
    AssignStmt,
    GoStmt,
    DeferStmt,
    ReturnStmt,
    BranchStmt,
    BlockStmt,
    IfStmt,
    CaseClause,
    SwitchStmt,
    TypeSwitchStmt,
    CommClause,
    SelectStmt,
    ForStmt,
    RangeStmt,
    BadDecl,
    GenDecl,
    FuncDecl,
    ImportSpec,
    ValueSpec,
    TypeSpec,
    Field,
    FieldList,
    GoFile,
);

/// Walk `root` in pre-order, calling `v.visit` on every node with its ancestor
/// path. The entry point for [`Visit`] consumers.
pub fn inspect_with_path<V: Visit>(root: &goast::GoFile, v: &mut V) {
    let mut path = AstNodePath::new();
    root.visit_with(v, &mut path);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{Mode, parse_file};
    use crate::token::FileSet;

    const SRC: &str = "package p\n\n\
        import \"encore.dev/pubsub\"\n\n\
        var T = pubsub.NewTopic(\"orders\")\n";

    fn parse(src: &str) -> goast::GoFile {
        parse_file(&FileSet::new(), "t.go", src, Mode::PARSE_COMMENTS).expect("parses")
    }

    #[test]
    fn eq_ignore_pos_ignores_whitespace_and_comments() {
        let a = parse(SRC);
        // Same structure, but shifted by leading blank lines and with a doc
        // comment added above the var — only positions and comments differ.
        let b = parse(&format!("\n\n// the orders topic\n{SRC}"));
        assert!(
            a.eq_ignore_pos(&b),
            "whitespace/comment-only edit should be structurally equal"
        );
        // Exact equality (the `parse`-query level) *does* differ: positions moved
        // and a comment was added, so `positions` re-runs to refresh them.
        assert!(a != b, "exact equality should see the shifted positions");
    }

    #[test]
    fn eq_ignore_pos_detects_a_structural_change() {
        let a = parse(SRC);
        let b = parse(&SRC.replace("\"orders\"", "\"payments\""));
        assert!(
            !a.eq_ignore_pos(&b),
            "a changed string literal is a structural change"
        );
    }

    #[test]
    fn visit_reaches_every_node_in_preorder_with_a_path() {
        // A visitor that finds the `pubsub.NewTopic(...)` call and checks that its
        // ancestor path includes the enclosing `var` spec (so the bind name is
        // reachable) — exercising both the pre-order walk and the edge path.
        struct V {
            calls: usize,
            saw_value_spec_parent: bool,
        }
        impl Visit for V {
            fn visit(&mut self, node: NodeRef<'_>, path: &AstNodePath<'_>) -> VisitControl {
                if let NodeRef::CallExpr(_) = node {
                    self.calls += 1;
                    self.saw_value_spec_parent =
                        path.iter().any(|f| matches!(f.node, NodeRef::ValueSpec(_)));
                }
                VisitControl::Continue
            }
        }
        let file = parse(SRC);
        let mut v = V {
            calls: 0,
            saw_value_spec_parent: false,
        };
        inspect_with_path(&file, &mut v);
        assert_eq!(v.calls, 1, "expected to visit exactly one call expression");
        assert!(
            v.saw_value_spec_parent,
            "the call's path should include its enclosing ValueSpec"
        );
    }
}
