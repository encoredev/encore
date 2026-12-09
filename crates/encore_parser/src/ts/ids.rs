//! Stable, span-independent identifiers for AST nodes.
//!
//! [`assign_ids`] walks a module in pre-order and hands each addressable node — every
//! expression, every object-literal property, and every module import/re-export
//! statement — a [`NodeId`](crate::ir::NodeId) equal to its pre-order index.
//! Because the index depends only on the *shape* of the tree (not byte positions),
//! the same node keeps its id across edits that merely shift spans — whitespace,
//! comments, or code inserted elsewhere. That is what lets the span-free summary
//! (which records node ids) be re-joined to freshly-parsed positions after the
//! structural pass has backdated.
//!
//! Properties are addressable (not just expressions) so a diagnostic about a
//! specific config field — e.g. litparser's "unexpected field" — can underline
//! just that property (`encrypted: true`) instead of the whole `{ … }` object: a
//! property's span isn't an expression, so without an id of its own it would
//! widen to the nearest enclosing expression (see [`SpanIndex::lookup`]).
//! Import/re-export statements are addressable for the same reason: an
//! import-level diagnostic underlines the whole statement, whose span no
//! expression encloses.
//!
//! This is the single source of truth for the id scheme: every pass that assigns
//! or resolves a `NodeId` must go through this function, so the structural side
//! and the positional side cannot drift.

use oxc_ast::ast;
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};

use crate::ir::{NodeId, PositionEntry, SourceRange};

use encore_tstypes::docs::DocComments;

/// An addressable AST node: one a [`NodeId`] is assigned to and a diagnostic can
/// point at. Every expression (resource handles are `NewExpression`/`CallExpression`,
/// as is every sub-expression), plus every object-literal property (so a field-level
/// diagnostic underlines just that property), plus every module import/re-export
/// statement (so an import-level diagnostic underlines the whole statement).
pub enum Node<'a, 'b> {
    Expr(&'b ast::Expression<'a>),
    Prop(&'b ast::ObjectPropertyKind<'a>),
    /// A statement importing another module: `import … from "m"`,
    /// `export … from "m"`, or `export * from "m"`. Always one of those three
    /// statement kinds; other statements are not addressable.
    Import(&'b ast::Statement<'a>),
}

impl Node<'_, '_> {
    /// The node's source span.
    pub fn span(&self) -> Span {
        match self {
            Node::Expr(e) => e.span(),
            Node::Prop(p) => p.span(),
            Node::Import(s) => s.span(),
        }
    }
}

/// Invoke `f(id, node)` for every addressable [`Node`] in `program`, in pre-order,
/// assigning each a stable [`NodeId`]. See the module docs for the stability
/// contract and why properties are addressable alongside expressions.
pub fn assign_ids<'a>(program: &ast::Program<'a>, f: impl for<'b> FnMut(NodeId, Node<'a, 'b>)) {
    struct V<F> {
        next: u32,
        f: F,
    }
    impl<'a, F: for<'b> FnMut(NodeId, Node<'a, 'b>)> V<F> {
        // Assign before recursing → pre-order: a parent node always gets a lower
        // id than the nodes nested inside it.
        fn assign(&mut self, node: Node<'a, '_>) {
            let id = NodeId(self.next);
            self.next += 1;
            (self.f)(id, node);
        }
    }
    impl<'a, F: for<'b> FnMut(NodeId, Node<'a, 'b>)> Visit<'a> for V<F> {
        fn visit_expression(&mut self, expr: &ast::Expression<'a>) {
            self.assign(Node::Expr(expr));
            walk::walk_expression(self, expr);
        }
        fn visit_object_property_kind(&mut self, prop: &ast::ObjectPropertyKind<'a>) {
            self.assign(Node::Prop(prop));
            walk::walk_object_property_kind(self, prop);
        }
        fn visit_statement(&mut self, stmt: &ast::Statement<'a>) {
            // Only the statements that import another module are addressable
            // (a plain `export { x }` re-exports nothing external).
            let imports_module = match stmt {
                ast::Statement::ImportDeclaration(_) | ast::Statement::ExportAllDeclaration(_) => {
                    true
                }
                ast::Statement::ExportNamedDeclaration(e) => e.source.is_some(),
                _ => false,
            };
            if imports_module {
                self.assign(Node::Import(stmt));
            }
            walk::walk_statement(self, stmt);
        }
    }
    let mut v = V { next: 0, f };
    v.visit_program(program);
}

/// Maps a source span back to the [`NodeId`] of the expression at that span.
///
/// Built over the same tree whose ids [`compute_positions`] resolves, so the
/// structural side and positional side agree. Used by the walk to turn the spans
/// that litparser errors carry into span-free [`NodeId`] locations.
pub struct SpanIndex<'p>(crate::span_index::SpanIndex<'p>);

impl<'p> SpanIndex<'p> {
    /// The index of the nodes `positions` places ([`compute_positions`]),
    /// made the first time it is looked in.
    pub fn new(positions: &'p [PositionEntry]) -> Self {
        Self(crate::span_index::SpanIndex::new(positions))
    }

    /// The id of the addressable node at exactly `span`, or — when the span isn't
    /// one itself (e.g. a binding pattern) — the smallest node that encloses it.
    /// `None` only when nothing encloses it (a top-level non-addressable node).
    pub fn lookup(&self, span: Span) -> Option<NodeId> {
        self.0.lookup(span.start, span.end)
    }
}

/// Recover the positional facts for every expression id in `program`: its current
/// source range, plus (for resource-shaped `new`/call expressions) its preceding
/// doc comment. The result is indexed by [`NodeId`] — ids are a contiguous
/// pre-order sequence, so the `Vec` *is* the `NodeId → fact` table.
///
/// Runs eagerly during [`super::parse_module`] (the tree is arena-bound and
/// dropped afterwards), supplying the up-to-date spans and docs that the
/// span-free summary deliberately omits.
pub(super) fn compute_positions(
    program: &ast::Program,
    docs: &DocComments,
    file_id: u32,
) -> Vec<PositionEntry> {
    let mut out = Vec::new();
    assign_ids(program, |id, node| {
        debug_assert_eq!(
            id.0 as usize,
            out.len(),
            "ids are dense and assigned in order"
        );
        // Doc comments are only meaningful on the resource-shaped expressions;
        // properties never carry one.
        let doc = match &node {
            Node::Expr(
                e @ (ast::Expression::NewExpression(_) | ast::Expression::CallExpression(_)),
            ) => docs.preceding(e.span().start),
            _ => None,
        };
        let span = node.span();
        out.push(PositionEntry {
            range: SourceRange::new(file_id, span.start, span.end),
            doc,
        });
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;

    /// A node's structural kind: which expression variant (as a coarse static
    /// name), or "a property". Enough to assert two trees have the same shape
    /// without comparing positions.
    fn kind(node: &Node) -> &'static str {
        match node {
            Node::Expr(e) => match e {
                ast::Expression::Identifier(_) => "ident",
                ast::Expression::StringLiteral(_) => "str",
                ast::Expression::ObjectExpression(_) => "object",
                ast::Expression::NewExpression(_) => "new",
                ast::Expression::CallExpression(_) => "call",
                _ => "other-expr",
            },
            Node::Prop(_) => "prop",
            Node::Import(_) => "import",
        }
    }

    /// `(id, node-kind, lo-byte-offset)` for every addressable node.
    fn shapes(src: &str) -> Vec<(NodeId, &'static str, u32)> {
        let allocator = Allocator::default();
        let ret = Parser::new(&allocator, src, SourceType::ts().with_module(true)).parse();
        assert!(!ret.panicked, "parses");
        let mut out = Vec::new();
        assign_ids(&ret.program, |id, node| {
            out.push((id, kind(&node), node.span().start));
        });
        out
    }

    /// Just the `(id, kind)` part — the structural identity, ignoring positions.
    fn ids_and_kinds(src: &str) -> Vec<(NodeId, &'static str)> {
        shapes(src).into_iter().map(|(id, k, _)| (id, k)).collect()
    }

    const BASE: &str = "import { Topic } from \"@encore.dev/sdk/pubsub\";\n\
                        export const a = new Topic(\"topic_a\", { deliveryGuarantee: \"k\" });\n\
                        export const b = new Topic(\"topic_b\", {});\n";

    #[test]
    fn ids_are_stable_across_a_leading_whitespace_shift() {
        let base = shapes(BASE);
        let shifted = shapes(&format!("\n\n{BASE}")); // every span moves by 2 bytes

        // Same structural identity (same ids, same expr kinds, same count)...
        assert_eq!(
            base.iter().map(|(i, k, _)| (*i, *k)).collect::<Vec<_>>(),
            shifted.iter().map(|(i, k, _)| (*i, *k)).collect::<Vec<_>>(),
        );
        // ...but the positions really did move (proving spans aren't what makes
        // the ids equal).
        assert!(
            base.iter()
                .zip(&shifted)
                .any(|((_, _, l0), (_, _, l1))| l0 != l1),
            "expected spans to differ after the shift"
        );
    }

    #[test]
    fn ids_are_stable_across_intra_config_whitespace() {
        // Reformat *inside* the first config object; tree shape is unchanged.
        let reformatted = BASE.replace(
            "{ deliveryGuarantee: \"k\" }",
            "{\n    deliveryGuarantee: \"k\",\n  }",
        );
        assert_eq!(ids_and_kinds(BASE), ids_and_kinds(&reformatted));
    }

    #[test]
    fn inserting_a_statement_preserves_earlier_ids() {
        // Insert a new topic between `a` and `b`. Pre-order means `a` and its
        // sub-expressions keep their ids; only ids from the insertion point on
        // are renumbered.
        let base = ids_and_kinds(BASE);
        let edited = ids_and_kinds(&BASE.replace(
            "export const b =",
            "export const inserted = new Topic(\"topic_x\", {});\nexport const b =",
        ));

        // The import statement and `a`'s nodes come first in pre-order: the
        // import, the `new Topic(...)`, the `"topic_a"` literal, the config
        // object, its `deliveryGuarantee: "k"` property, and the `"k"` literal.
        // That shared prefix must be byte-for-byte identical in both files...
        let prefix = 6;
        assert_eq!(base[..prefix], edited[..prefix]);
        // ...and the insertion only adds nodes (the existing tail is just
        // renumbered, never reaching back to disturb the prefix above).
        assert!(edited.len() > base.len());
    }
}
