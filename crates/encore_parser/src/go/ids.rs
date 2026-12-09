//! Stable, span-independent identifiers for Go syntax nodes — the Go counterpart
//! of [`crate::ts::ids`], operating on the flat tree
//! ([`encore_goparser::flat`]) via its [`Visit`] walk rather than oxc.
//!
//! [`assign_ids`] walks the tree in pre-order and hands every node a
//! [`NodeId`](crate::ir::NodeId) equal to its pre-order index. Because the index
//! depends only on the *shape* of the tree — not byte offsets and not comments
//! (comments are not part of the walk) — a node keeps
//! its id across edits that merely shift positions or change comment text. That
//! is what lets the span-free summary (which records node ids) be re-joined to
//! freshly-parsed positions after the structural pass has backdated.
//!
//! The structural equality behind `StructuralGoModule` is [`super::eq_ignore_pos`]
//! (the flat tree's [`Ast::eq_ignore_pos`]); it ignores
//! exactly what this walk ignores — positions and comments — so a backdated
//! summary's ids still index the fresh [`positions`] vec.

use std::cell::OnceCell;
use std::collections::HashMap;

use encore_goparser::flat::visit::{AstNodePath, NodeRef, Visit, VisitControl, inspect_with_path};
use encore_goparser::flat::{Ast, BasicLit, CommentGroupId, Decl, ExprId, FieldId, Ident, Spec};
use encore_goparser::token::Pos;

use crate::ir::{NodeId, PositionEntry};

use super::parse::ParsedGoModule;

/// Structural equality that ignores source positions and most comments — the Go
/// analogue of `ts::eq_ignore_pos`, and the equality behind `StructuralGoModule`.
/// Two files compare equal exactly when their id-bearing tree shape is unchanged,
/// so a whitespace- or comment-only edit lets the resolver in `resolved_items`
/// backdate while a backdated summary's ids still index the fresh [`positions`].
///
/// # Directives are the exception
///
/// `//encore:` comments are *declarations*, not documentation: adding
/// `//encore:api` to a function makes it an endpoint. The tree comparison in
/// `encore_goparser` treats every comment as equal — correctly, since that crate
/// knows nothing about Encore — so a directive edit would otherwise leave the
/// structure unchanged and discovery would never re-run.
///
/// Comparing the directive text here restores that, without giving up the
/// firewall for ordinary doc comments, which remain ignored.
pub fn eq_ignore_pos(a: &Ast, b: &Ast) -> bool {
    a.eq_ignore_pos(b) && directives(a) == directives(b)
}

/// The text of every `encore:` directive in a file, in source order.
fn directives(ast: &Ast) -> Vec<&str> {
    ast.list(ast.file.comments)
        .iter()
        .flat_map(|&group| ast.list(ast.comment_group(group).list))
        .filter_map(|comment| {
            let text = ast.str(comment.text).trim_start_matches("//").trim_start();
            text.starts_with("encore:").then_some(text)
        })
        .collect()
}

/// Invoke `f(id, node)` for every node in `ast`, in pre-order, assigning each a
/// stable [`NodeId`]. The traversal is the flat tree's walk, which skips
/// comments and positions, so the id sequence depends only on tree shape.
pub fn assign_ids<'a>(ast: &'a Ast, f: impl FnMut(NodeId, NodeRef<'a>)) {
    struct Assign<F> {
        next: u32,
        f: F,
    }
    impl<'a, F: FnMut(NodeId, NodeRef<'a>)> Visit<'a> for Assign<F> {
        fn visit(&mut self, node: NodeRef<'a>, _path: &AstNodePath<'a>) -> VisitControl {
            // Assign before recursing → pre-order: a parent always gets a lower
            // id than the nodes nested inside it.
            let id = NodeId(self.next);
            self.next += 1;
            (self.f)(id, node);
            VisitControl::Continue
        }
    }
    let mut v = Assign { next: 0, f };
    inspect_with_path(ast, &mut v);
}

/// A node whose span the walk can look up: an expression, or one of the
/// nodes embedded in others (a selector's name, an import's path).
pub(crate) trait Spanned {
    fn span(&self, ast: &Ast) -> (Pos, Pos);
}

impl Spanned for ExprId {
    fn span(&self, ast: &Ast) -> (Pos, Pos) {
        (ast.expr_pos(*self), ast.expr_end(*self))
    }
}

impl Spanned for Ident {
    fn span(&self, ast: &Ast) -> (Pos, Pos) {
        (self.name_pos, ast.ident_end(*self))
    }
}

impl Spanned for BasicLit {
    fn span(&self, ast: &Ast) -> (Pos, Pos) {
        (self.value_pos, ast.basic_lit_end(*self))
    }
}

impl Spanned for FieldId {
    fn span(&self, ast: &Ast) -> (Pos, Pos) {
        (ast.field_pos(*self), ast.field_end(*self))
    }
}

/// Maps a node's `(start, end)` positions back to its [`NodeId`].
///
/// Built over the same tree whose ids [`positions`] later resolves, so the
/// structural side and positional side agree. Keys are raw positions
/// (`base + offset`); since both `build` and `node_id` use them consistently, no
/// base adjustment is needed here (that happens only when producing the final
/// [`SourceRange`]s in [`positions`]).
///
/// The table is built on the first lookup. Most files declare and use no
/// resources, so most walks never look anything up, and indexing every node of
/// every file up front was a large share of a big app's parse.
pub struct SpanIndex<'f> {
    ast: &'f Ast,
    table: OnceCell<SpanTable>,
}

struct SpanTable {
    exact: HashMap<(i32, i32), NodeId>,
    spans: Vec<(i32, i32, NodeId)>,
}

impl<'f> SpanIndex<'f> {
    pub fn build(ast: &'f Ast) -> Self {
        Self {
            ast,
            table: OnceCell::new(),
        }
    }

    fn table(&self) -> &SpanTable {
        self.table.get_or_init(|| {
            let ast = self.ast;
            let mut exact = HashMap::new();
            let mut spans = Vec::new();
            assign_ids(ast, |id, node| {
                let key = (node.pos(ast).0, node.end(ast).0);
                exact.insert(key, id);
                spans.push((key.0, key.1, id));
            });
            SpanTable { exact, spans }
        })
    }

    /// The id of the node at exactly `(lo, hi)`, or the smallest node enclosing
    /// it. `None` only when nothing encloses the range.
    pub fn lookup(&self, lo: i32, hi: i32) -> Option<NodeId> {
        let table = self.table();
        if let Some(id) = table.exact.get(&(lo, hi)) {
            return Some(*id);
        }
        table
            .spans
            .iter()
            .filter(|(elo, ehi, _)| *elo <= lo && hi <= *ehi)
            .min_by_key(|(elo, ehi, _)| ehi - elo)
            .map(|(_, _, id)| *id)
    }

    /// The id of a node, looked up by its span.
    pub(crate) fn node_id(&self, node: &dyn Spanned) -> Option<NodeId> {
        let (lo, hi) = node.span(self.ast);
        self.lookup(lo.0, hi.0)
    }
}

/// Recover the positional facts for every node id in `module`: its current source
/// range, plus (for resource constructor expressions) the doc comment on the
/// enclosing declaration. Indexed by [`NodeId`] — ids are a contiguous pre-order
/// sequence, so the `Vec` *is* the `NodeId → fact` table.
///
/// Runs on the freshly-parsed module every edit (it is cheap), supplying the
/// up-to-date offsets and docs the span-free summary deliberately omits.
pub fn positions(module: &ParsedGoModule) -> Vec<PositionEntry> {
    let ast = &*module.file;
    let docs = doc_by_pos(ast);
    let mut out = Vec::new();
    assign_ids(ast, |id, node| {
        debug_assert_eq!(
            id.0 as usize,
            out.len(),
            "ids are dense and assigned in order"
        );
        let (lo, hi) = (node.pos(ast), node.end(ast));
        out.push(PositionEntry {
            range: module.range(lo, hi),
            doc: docs.get(&(lo.0, hi.0)).cloned(),
        });
    });
    out
}

/// Build a map from a top-level declaration *value* expression's raw `(lo, hi)`
/// positions to its doc comment (e.g. the comment above
/// `var T = pubsub.NewTopic(...)`). The resource extractor uses that value
/// expression as the resource's node, so this attaches the doc to the right id.
///
/// In a grouped `var ( ... )` the comment above an entry is the entry's own
/// (Go keeps it on the `ValueSpec`, not the `GenDecl`), and it wins; an entry
/// without one has the group's.
fn doc_by_pos(ast: &Ast) -> HashMap<(i32, i32), String> {
    let mut map = HashMap::new();
    for &decl in ast.list(ast.file.decls) {
        let Decl::Gen(gen_decl) = ast.decl(decl) else {
            continue;
        };
        let group_doc = comment_text(ast, gen_decl.doc);
        for &spec in ast.list(gen_decl.specs) {
            let Spec::Value(value_spec) = ast.spec(spec) else {
                continue;
            };
            let Some(doc) = comment_text(ast, value_spec.doc).or_else(|| group_doc.clone()) else {
                continue;
            };
            for &value in ast.list(value_spec.values) {
                map.insert((ast.expr_pos(value).0, ast.expr_end(value).0), doc.clone());
            }
        }
    }
    map
}

/// Render a comment group into a trimmed doc string, stripping the `//` / `/* */`
/// markers from each comment line. `None` if absent or empty.
pub(crate) fn comment_text(ast: &Ast, group: Option<CommentGroupId>) -> Option<String> {
    let mut result = String::new();
    for comment in ast.list(ast.comment_group(group?).list) {
        let text = ast.str(comment.text);
        let stripped = if let Some(rest) = text.strip_prefix("//") {
            rest.trim()
        } else {
            text.trim_start_matches("/*").trim_end_matches("*/").trim()
        };
        result.push_str(stripped);
        result.push('\n');
    }
    let trimmed = result.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}
