//! TypeScript frontend: pure functions over oxc (the same parser rolldown uses
//! in `encore-ts-build`) that discover Encore infrastructure resources and
//! produce the language-agnostic [`crate::ir`] summaries. No salsa here — the
//! salsa queries in `crate::queries` wrap these.
//!
//! The oxc AST is arena-allocated, so — like the `syn` tree in [`crate::rs`] —
//! it can't be stored in salsa. [`parse_module`] therefore runs the whole
//! language pipeline eagerly and reduces it to [`ParsedTsModule`], a plain data
//! bundle; the queries below just read from it:
//!   * [`parse_module`] → [`ParsedTsModule`] (summaries + positions + text hash).
//!   * [`walk_module`] → the precomputed span-free summaries + diagnostics.
//!   * [`positions`] → the precomputed ranges + docs indexed by `NodeId`.
//!   * [`eq_ignore_pos`] → the span-ignoring structural equality that lets the
//!     discovery output backdate on cosmetic edits.

pub mod config;
pub mod deps;
mod env;
mod ids;
pub mod labels;
pub mod parse;
mod parseutil;
mod resources;
mod usage;
pub mod uses;
mod walk;

pub use ids::{SpanIndex, assign_ids};
pub use parse::{ParsedTsModule, parse_module};

use crate::ir::{DiagDescriptor, PositionEntry, ResourceSummary};

/// The span-free resource summaries + diagnostics discovered in `module`,
/// precomputed during [`parse_module`].
pub fn walk_module(module: &ParsedTsModule) -> (Vec<ResourceSummary>, Vec<DiagDescriptor>) {
    (module.summaries.clone(), module.diagnostics.clone())
}

/// Everything the walk found in `module`, precomputed during [`parse_module`]:
/// resources, diagnostics, `named` Binds, usage candidates and the services it
/// names.
pub fn walk_result(module: &ParsedTsModule) -> crate::queries::StructuralResult {
    crate::queries::StructuralResult {
        summaries: module.summaries.clone(),
        diagnostics: module.diagnostics.clone(),
        named_binds: module.named_binds.clone(),
        usage_candidates: module.usage_candidates.clone(),
        service_refs: module.service_refs.clone(),
        env_reads: module.env_reads.clone(),
    }
}

/// The fresh source ranges + docs for `module`, precomputed during
/// [`parse_module`] and indexed by [`NodeId`](crate::ir::NodeId).
pub fn positions(module: &ParsedTsModule) -> Vec<PositionEntry> {
    module.positions.clone()
}

/// Structural equality ignoring positions and comments. Everything the walk
/// produces is span-free (summaries and diagnostics address nodes by
/// [`NodeId`](crate::ir::NodeId), a pre-order index that ignores byte offsets),
/// so comparing it *is* the span-ignoring comparison — and it is exact: the
/// discovery output in `resolved_items` backdates precisely when nothing it
/// computes changed. A cosmetic edit (whitespace, comments, reformatting)
/// leaves the tree shape and thus every summary untouched; a content edit to a
/// resource changes its summary and re-runs discovery's dependents.
pub fn eq_ignore_pos(a: &ParsedTsModule, b: &ParsedTsModule) -> bool {
    a.summaries == b.summaries
        && a.diagnostics == b.diagnostics
        && a.named_binds == b.named_binds
        && a.usage_candidates == b.usage_candidates
        && a.service_refs == b.service_refs
        && a.env_reads == b.env_reads
}
