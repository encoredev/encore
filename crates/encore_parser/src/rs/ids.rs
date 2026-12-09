//! Stable, span-independent identifiers for Rust AST nodes — the Rust counterpart
//! of [`crate::go::ids`], operating on the typed [`syn`] tree.
//!
//! [`assign_ids`] walks every expression in pre-order and hands each a
//! [`NodeId`](crate::ir::NodeId) equal to its pre-order index. Because the index
//! depends only on the *shape* of the expression tree — not byte offsets and not
//! doc comments — a node keeps its id across edits that merely shift positions or
//! change comment text. That is what lets the span-free summary (which records
//! node ids) be re-joined to freshly-parsed positions.
//!
//! Resource extractors anchor on expressions (the constructor call, the name
//! literal, config field values), so ids are assigned to expressions only — that
//! is exactly the set of spans the extractors ever look up.
//!
//! Unlike Go/TypeScript, the `syn` tree is not `Send + Sync` (proc-macro2 interns
//! through thread-locals), so it can't be stored in salsa. Everything this module
//! computes — node ids, positions, the structural fingerprint — is therefore done
//! eagerly during [`super::parse_module`] and reduced to plain data.

use std::collections::HashMap;

use proc_macro2::Span;
use syn::visit::{self, Visit};
use syn::visit_mut::VisitMut;

use crate::ir::{NodeId, PositionEntry, SourceRange};

use super::parseutil::MacroBodies;
use super::range::Offsets;

/// Invoke `f(id, expr)` for every expression in `file`, in pre-order, assigning
/// each a stable [`NodeId`]. The traversal is the [`Visit`] walk restricted to
/// expressions, so the id sequence depends only on the expression-tree shape.
/// The expressions a macro's body reads as ([`macro_body`](super::parseutil::macro_body), read through
/// `bodies`) are part of it.
pub fn assign_ids(file: &syn::File, bodies: &MacroBodies, f: impl FnMut(NodeId, &syn::Expr)) {
    struct Assign<'b, F> {
        next: u32,
        bodies: &'b MacroBodies,
        f: F,
    }
    impl<F: FnMut(NodeId, &syn::Expr)> Visit<'_> for Assign<'_, F> {
        fn visit_expr(&mut self, e: &syn::Expr) {
            // Assign before recursing → pre-order: a parent always gets a lower
            // id than the expressions nested inside it.
            let id = NodeId(self.next);
            self.next += 1;
            (self.f)(id, e);
            visit::visit_expr(self, e);
        }
        fn visit_macro(&mut self, mac: &syn::Macro) {
            let body = self.bodies.get(mac);
            for stmt in body.iter() {
                self.visit_stmt(stmt);
            }
        }
        // A `macro_rules!` definition is a pattern for code, not code.
        fn visit_item_macro(&mut self, item: &syn::ItemMacro) {
            if item.ident.is_none() {
                visit::visit_item_macro(self, item);
            }
        }
    }
    let mut v = Assign { next: 0, bodies, f };
    v.visit_file(file);
}

/// Maps an expression's byte range back to its [`NodeId`], over the same tree
/// [`index_file`] positions, so the structural side and positional side
/// agree.
pub struct SpanIndex {
    /// Every expression's range and id, sorted: by range, then by id.
    spans: Vec<(u32, u32, NodeId)>,
    /// The file's byte offsets, that ranges are read in.
    offsets: Offsets,
}

impl SpanIndex {
    /// The id at exactly `lo..hi` — the innermost expression there, where
    /// several share the range — or else the smallest expression around it.
    fn lookup(&self, lo: u32, hi: u32) -> Option<NodeId> {
        // Past the last entry at exactly `lo..hi`, so the one before it is
        // that entry, if there is one.
        let end = self
            .spans
            .partition_point(|&(elo, ehi, _)| (elo, ehi) <= (lo, hi));
        if let Some(&(elo, ehi, id)) = end.checked_sub(1).map(|i| &self.spans[i])
            && (elo, ehi) == (lo, hi)
        {
            return Some(id);
        }
        self.spans
            .iter()
            .filter(|(elo, ehi, _)| *elo <= lo && hi <= *ehi)
            .min_by_key(|(elo, ehi, _)| ehi - elo)
            .map(|(_, _, id)| *id)
    }

    /// The id of an AST node, looked up by its span (which extractors get from a
    /// node via [`syn::spanned::Spanned`]).
    pub fn node_id(&self, span: Span) -> Option<NodeId> {
        let (lo, hi) = self.offsets.span(span);
        self.lookup(lo, hi)
    }

    /// The id of the expression at byte range `range` (see
    /// [`Offsets::expr_range`]).
    pub fn node_id_at(&self, range: (u32, u32)) -> Option<NodeId> {
        self.lookup(range.0, range.1)
    }

    /// The file's byte offsets, that the index's ranges are in.
    pub fn offsets(&self) -> &Offsets {
        &self.offsets
    }
}

/// The span index and the positional facts of every node id in `file`, from
/// one walk: each expression's current source range, plus (for resource
/// constructor expressions) the doc comment on the enclosing `static`/`const`
/// declaration. The positions are indexed by [`NodeId`] — ids are a contiguous
/// pre-order sequence, so the `Vec` *is* the `NodeId → fact` table.
pub fn index_file(
    file: &syn::File,
    bodies: &MacroBodies,
    offsets: Offsets,
    file_id: u32,
) -> (SpanIndex, Vec<PositionEntry>) {
    let docs = doc_by_span(file, &offsets);
    let mut spans = Vec::new();
    let mut positions = Vec::new();
    assign_ids(file, bodies, |id, expr| {
        debug_assert_eq!(
            id.0 as usize,
            positions.len(),
            "ids are dense and assigned in order"
        );
        let range = offsets.expr_range(expr);
        spans.push((range.0, range.1, id));
        positions.push(PositionEntry {
            range: SourceRange::new(file_id, range.0, range.1),
            doc: match docs.is_empty() {
                true => None,
                false => docs.get(&range).cloned(),
            },
        });
    });
    // Pre-order is close to sorted already: parents start where or before
    // their children do.
    spans.sort_unstable();
    (SpanIndex { spans, offsets }, positions)
}

/// The canonical structural fingerprint of `file`: a hash of its doc-stripped
/// tree. `syn`'s `Hash` ignores spans, and `syn::parse_file` discards non-doc
/// comments, so the hash ignores exactly positions and comments — the Rust
/// analogue of Go's `eq_ignore_pos`. Two files compare structurally equal when
/// their hashes match, letting the resolver backdate on cosmetic edits while
/// capturing every meaningful change. (Hashed rather than rendered: rendering a
/// file's token stream to text costs more than parsing it.)
pub fn structural_hash(file: &syn::File) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    strip_docs(file).hash(&mut hasher);
    hasher.finish()
}

/// Build a map from a resource constructor expression's byte range to the doc
/// comment on its enclosing `static`/`const` item (e.g. the comment above
/// `static DB: Database = postgres::Database::new(...)`). The resource extractor
/// uses that initializer expression as the resource's node, so this attaches the
/// doc to the right id.
fn doc_by_span(file: &syn::File, offsets: &Offsets) -> HashMap<(u32, u32), String> {
    let mut map = HashMap::new();
    collect_docs(&file.items, offsets, &mut map);
    map
}

fn collect_docs(items: &[syn::Item], offsets: &Offsets, map: &mut HashMap<(u32, u32), String>) {
    for item in items {
        match item {
            syn::Item::Static(s) => {
                if let Some(doc) = doc_text(&s.attrs) {
                    insert_doc(map, offsets, &s.expr, doc);
                }
            }
            syn::Item::Const(c) => {
                if let Some(doc) = doc_text(&c.attrs) {
                    insert_doc(map, offsets, &c.expr, doc);
                }
            }
            // Resources can be declared inside an inline module; recurse so their
            // docs are found too.
            syn::Item::Mod(m) => {
                if let Some((_, inner)) = &m.content {
                    collect_docs(inner, offsets, map);
                }
            }
            _ => {}
        }
    }
}

/// Attaches `doc` to an item's initializer and, where that is a constructor
/// with options chained on, to the constructor too: a resource's node is one
/// or the other.
fn insert_doc(
    map: &mut HashMap<(u32, u32), String>,
    offsets: &Offsets,
    init: &syn::Expr,
    doc: String,
) {
    let mut expr = init;
    loop {
        map.insert(offsets.expr_range(expr), doc.clone());
        match expr {
            syn::Expr::MethodCall(call) => expr = &call.receiver,
            _ => break,
        }
    }
}

/// Join an item's `#[doc]` attributes (which `syn` produces from `///` / `/** */`
/// comments) into a trimmed doc string. `None` if there are none.
pub(super) fn doc_text(attrs: &[syn::Attribute]) -> Option<String> {
    let mut result = String::new();
    for attr in attrs {
        if !attr.path().is_ident("doc") {
            continue;
        }
        if let syn::Meta::NameValue(nv) = &attr.meta
            && let syn::Expr::Lit(syn::ExprLit {
                lit: syn::Lit::Str(s),
                ..
            }) = &nv.value
        {
            result.push_str(s.value().trim());
            result.push('\n');
        }
    }
    let trimmed = result.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Return a clone of `file` with all `#[doc]` attributes stripped from every node.
/// `syn`'s `PartialEq`/token rendering already ignores spans, so the stripped
/// clone gives a structural identity that ignores positions *and* comments.
fn strip_docs(file: &syn::File) -> syn::File {
    struct StripDocs;
    impl VisitMut for StripDocs {
        fn visit_attributes_mut(&mut self, attrs: &mut Vec<syn::Attribute>) {
            attrs.retain(|a| !a.path().is_ident("doc"));
        }
    }
    let mut f = file.clone();
    StripDocs.visit_file_mut(&mut f);
    f
}
