//! Pure Rust parsing on top of [`syn`] (layer 1). This module knows nothing
//! about salsa; the salsa `parse` query simply calls [`parse_module`].
//!
//! The `syn` AST is **not** `Send + Sync` (proc-macro2 interns through
//! thread-locals), so — unlike the Go tree — it can't be stored in salsa and
//! flowed through the `parse → structure → resolved_items → positions` pipeline.
//! Instead [`parse_module`] runs that whole pipeline eagerly on the local tree
//! and reduces it to [`ParsedRsModule`], a plain `Send + Sync` data bundle: the
//! discovered resource summaries, their fresh positions, a doc-stripped
//! structural fingerprint (for the firewall), and a hash of the source text. The
//! later salsa queries just read from this bundle.
//!
//! Rust positions come from [`proc_macro2::Span::byte_range`], which is accurate
//! when the file is parsed from a string (outside a proc-macro), so a span maps
//! straight to the byte offsets a [`SourceRange`] needs.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};

use crate::ir::{
    DiagDescriptor, Diagnostic, ErrorCode, NamedBind, PositionEntry, ResourceKind, ResourceSummary,
    ServiceRef, SourceRange, UsageCandidate,
};

use super::ids::{index_file, structural_hash};
use super::labels::LabelType;
use super::parseutil::{MacroBodies, UseTable};
use super::range::Offsets;
use super::usage::{ModDecl, UseItem};

/// A parsed Rust file reduced to the `Send + Sync` facts the salsa layer needs.
/// Holds no `syn` nodes (which aren't thread-safe); the syn tree is consumed and
/// dropped inside [`parse_module`].
#[derive(Debug)]
pub struct ParsedRsModule {
    pub file_id: u32,
    /// The span-free resources discovered by the walk (node ids, not ranges).
    pub(super) summaries: Vec<ResourceSummary>,
    /// The walk's span-free diagnostics (node ids, resolved to ranges later).
    pub(super) diagnostics: Vec<DiagDescriptor>,
    /// Fresh source ranges + docs, indexed by [`NodeId`](crate::ir::NodeId).
    pub(super) positions: Vec<PositionEntry>,
    /// The `named` Binds the walk found.
    pub(super) named_binds: Vec<NamedBind>,
    /// Every reference to a name that may be a Bind (see [`super::usage`]).
    pub(super) usage_candidates: Vec<UsageCandidate>,
    /// The services the file names (see [`super::usage`]).
    pub(super) service_refs: Vec<ServiceRef>,
    /// The environment variables the file reads by name.
    pub(super) env_reads: Vec<crate::ir::EnvRead>,
    /// The file's out-of-line `mod` declarations, which grow the module tree.
    pub(super) mod_decls: Vec<ModDecl>,
    /// The file's module-level `use` items.
    pub(super) use_items: Vec<UseItem>,
    /// The file's type definitions, for config schemas. Positioned, so read
    /// through `parse`, never the structural view (see [`super::types`]).
    pub(super) type_table: super::types::TypeTable,
    /// Request Context field types by initializer offset, including named Binds.
    pub(super) field_types: BTreeMap<u32, super::config::FieldType>,
    pub(super) message_types: super::config::pubsub::MessageTypes,
    /// The file's label types.
    pub(super) label_types: Vec<LabelType>,
    /// A hash of the doc-stripped, span-free tree (see
    /// [`structural_hash`](super::ids::structural_hash)), compared by
    /// [`super::eq_ignore_pos`] so cosmetic edits let the resolver backdate.
    pub(super) structural: u64,
    /// A hash of the raw source text. `parse` must report a change on *any* edit
    /// (whitespace included) so [`super::positions`] refreshes its byte offsets;
    /// the structural fingerprint above deliberately ignores whitespace, so the
    /// text hash is what distinguishes a cosmetic edit at the `parse` level.
    text_hash: u64,
}

impl ParsedRsModule {
    /// The file's out-of-line `mod` declarations.
    pub fn mod_decls(&self) -> &[ModDecl] {
        &self.mod_decls
    }

    /// The file's module-level `use` items.
    pub fn use_items(&self) -> &[UseItem] {
        &self.use_items
    }

    /// The file's type definitions.
    pub fn type_table(&self) -> &super::types::TypeTable {
        &self.type_table
    }
}

impl PartialEq for ParsedRsModule {
    /// Exact equality: same file and same source text (via its hash). Any edit —
    /// including whitespace, which the structural fingerprint ignores — yields a
    /// different text hash, so `parse` reports a change and the cheap downstream
    /// `positions` refresh. The span-ignoring backdate lives one level up, in
    /// `StructuralModule`'s equality — see [`super::eq_ignore_pos`].
    fn eq(&self, other: &Self) -> bool {
        self.file_id == other.file_id && self.text_hash == other.text_hash
    }
}

fn hash_text(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Parse a single Rust source file and reduce it to a [`ParsedRsModule`]. A fatal
/// parse error yields `None` for the module plus a [`ErrorCode::SyntaxError`]
/// diagnostic per reported error.
pub fn parse_module(
    file_id: u32,
    path: &str,
    text: &str,
) -> (Option<ParsedRsModule>, Vec<Diagnostic>) {
    let parsed = reduce(file_id, path, text);
    // proc-macro2 keeps the text of every file parsed on a thread, for its
    // spans, until the thread ends: a daemon thread would hold every Rust
    // file it ever parsed, and wrap its spans past 4 GiB. Spans are made only
    // here and none outlive the tree, which is gone by now, so the thread's
    // can go.
    proc_macro2::extra::invalidate_current_thread_spans();
    parsed
}

fn reduce(file_id: u32, _path: &str, text: &str) -> (Option<ParsedRsModule>, Vec<Diagnostic>) {
    let file = match syn::parse_file(text) {
        Ok(file) => file,
        Err(err) => {
            // `syn::Error` can carry several parse errors; surface each.
            let diagnostics = err
                .into_iter()
                .map(|e| {
                    let range = e.span().byte_range();
                    Diagnostic::error(
                        ErrorCode::SyntaxError,
                        e.to_string(),
                        Some(SourceRange::new(
                            file_id,
                            range.start as u32,
                            range.end as u32,
                        )),
                    )
                })
                .collect();
            return (None, diagnostics);
        }
    };

    // Run the whole language pipeline here, on the local (non-Send) tree, and keep
    // only the plain-data results.
    let bodies = MacroBodies::default();
    let offsets = Offsets::of(text, &file);
    let (index, positions) = index_file(&file, &bodies, offsets, file_id);
    let uses = UseTable::build(&file);
    let (summaries, named_binds, mut diagnostics) = super::walk::extract(&file, &uses, &index);
    let structural = structural_hash(&file);
    let use_items = super::usage::use_items(&file);
    let candidates = super::usage::candidates(&file, &use_items, &uses, &index, &bodies);
    diagnostics.extend(candidates.diagnostics);
    let mod_decls = super::usage::mod_decls(&file);
    let type_table = super::types::type_table(&file);
    let fields = summaries
        .iter()
        .filter(|s| s.kind == ResourceKind::ContextField)
        .map(|s| s.node_id)
        .chain(
            named_binds
                .iter()
                .filter(|b| b.resource.kind == ResourceKind::ContextField)
                .map(|b| b.node_id),
        )
        .map(|id| positions[id.0 as usize].range.lo)
        .collect::<BTreeSet<_>>();
    let mut field_types = BTreeMap::new();
    if !fields.is_empty() {
        super::config::collect_field_types(
            &file.items,
            &fields,
            index.offsets(),
            &mut Vec::new(),
            &mut field_types,
        );
    }
    let message_types = super::config::pubsub::message_types(&file);
    let label_types = super::labels::label_types(&file);

    let module = ParsedRsModule {
        file_id,
        summaries,
        diagnostics,
        positions,
        named_binds,
        usage_candidates: candidates.usage,
        service_refs: candidates.service_refs,
        env_reads: candidates.env_reads,
        mod_decls,
        use_items,
        type_table,
        field_types,
        message_types,
        label_types,
        structural,
        text_hash: hash_text(text),
    };
    (Some(module), Vec::new())
}
