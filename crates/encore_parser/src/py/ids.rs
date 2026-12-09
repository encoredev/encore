//! Stable, position-independent identifiers for Python AST nodes — the Python
//! counterpart of [`crate::rs::ids`], operating on ruff's typed AST.
//!
//! [`assign_ids`] walks every expression in pre-order and hands each a
//! [`NodeId`](crate::ir::NodeId) equal to its pre-order index. Because the index
//! depends only on the *shape* of the expression tree — not byte offsets and not
//! comments (which ruff drops as trivia) — a node keeps its id across edits that
//! merely shift positions or change comments. That is what lets the span-free
//! summary (which records node ids) be re-joined to freshly-parsed positions.

use ruff_python_ast::visitor::{Visitor, walk_body, walk_expr};
use ruff_python_ast::{Expr, Stmt};
use ruff_text_size::{Ranged, TextRange};

use crate::ir::{NodeId, PositionEntry, SourceRange};

/// Invoke `f(id, range)` for every expression in `body`, in pre-order, assigning
/// each a stable [`NodeId`]. The traversal is the ruff [`Visitor`] walk restricted
/// to expressions, so the id sequence depends only on the expression-tree shape.
pub fn assign_ids(body: &[Stmt], f: impl FnMut(NodeId, TextRange)) {
    struct Assign<F> {
        next: u32,
        f: F,
    }
    impl<'a, F: FnMut(NodeId, TextRange)> Visitor<'a> for Assign<F> {
        fn visit_expr(&mut self, e: &'a Expr) {
            // Assign before recursing → pre-order: a parent always gets a lower id
            // than the expressions nested inside it.
            let id = NodeId(self.next);
            self.next += 1;
            (self.f)(id, e.range());
            walk_expr(self, e);
        }
    }
    let mut v = Assign { next: 0, f };
    walk_body(&mut v, body);
}

/// Maps an expression's byte range back to its [`NodeId`], over the same tree
/// [`compute_positions`] resolves, so the structural side and positional side agree.
pub struct SpanIndex<'p>(crate::span_index::SpanIndex<'p>);

impl<'p> SpanIndex<'p> {
    /// The index of the nodes `positions` places ([`compute_positions`]),
    /// made the first time it is looked in.
    pub fn new(positions: &'p [PositionEntry]) -> Self {
        Self(crate::span_index::SpanIndex::new(positions))
    }

    /// The id of an AST node, looked up by its range.
    pub fn node_id(&self, range: TextRange) -> Option<NodeId> {
        self.0.lookup(range.start().to_u32(), range.end().to_u32())
    }
}

/// Recover the positional facts for every node id in `body`: its current source
/// range. Indexed by [`NodeId`] — ids are a contiguous pre-order sequence, so the
/// `Vec` *is* the `NodeId → fact` table.
///
/// Milestone 1 attaches no doc comment to Python resources (Python has no
/// doc-comment-on-assignment convention), so `doc` is always `None`.
pub fn compute_positions(body: &[Stmt], file_id: u32) -> Vec<PositionEntry> {
    let mut out = Vec::new();
    assign_ids(body, |id, range| {
        debug_assert_eq!(
            id.0 as usize,
            out.len(),
            "ids are dense and assigned in order"
        );
        out.push(PositionEntry {
            range: SourceRange::new(file_id, range.start().to_u32(), range.end().to_u32()),
            doc: None,
        });
    });
    out
}
