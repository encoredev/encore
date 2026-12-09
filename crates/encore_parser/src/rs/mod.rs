//! The Rust frontend (layer 2), the counterpart of [`crate::go`] and
//! [`crate::ts`]. Pure functions on top of the generic [`syn`] AST; the salsa
//! `parse`/`resolved_items`/`positions` queries call into here. Knows nothing
//! about salsa itself.
//!
//! Unlike Go/TypeScript the `syn` tree is not `Send + Sync`, so it can't be stored
//! in salsa. [`parse_module`] therefore runs the whole language pipeline eagerly
//! and reduces it to [`ParsedRsModule`], a plain data bundle; the queries below
//! just read from it:
//!   * [`parse_module`] → [`ParsedRsModule`] (summaries + positions + fingerprint).
//!   * [`walk_module`] → the precomputed span-free summaries + diagnostics.
//!   * [`positions`] → the precomputed ranges + docs indexed by `NodeId`.
//!   * [`eq_ignore_pos`] → the span-ignoring structural equality that lets the
//!     resolver skip on cosmetic edits.
//!
//! Resources are declared as module-scope `static`/`const` items whose
//! initializer is a `const fn` constructor call resolving (through the file's
//! `use` table) to `encore::<module>::<Type>::new(...)`, e.g.
//! `static DB: postgres::Database = postgres::Database::new("hello").migrations("./migrations")`.
//! This is the direct analogue of Go's `pubsub.NewTopic("name", cfg)`, keyed on
//! an associated-fn path instead of a package function.

pub mod config;
pub mod deps;
pub mod ids;
pub mod labels;
pub(crate) mod litparse;
pub mod parse;
mod parseutil;
pub(crate) mod range;
mod resources;
pub mod types;
pub mod usage;
pub mod uses;
mod walk;

pub use parse::{ParsedRsModule, parse_module};

use crate::ir::{DiagDescriptor, PositionEntry, ResourceSummary};

/// The span-free resource summaries + diagnostics discovered in `module`,
/// precomputed during [`parse_module`].
pub fn walk_module(module: &ParsedRsModule) -> (Vec<ResourceSummary>, Vec<DiagDescriptor>) {
    (module.summaries.clone(), module.diagnostics.clone())
}

/// Everything the walk found in `module`, precomputed during [`parse_module`]:
/// resources, diagnostics, `named` Binds and usage candidates. Derived from the
/// token stream [`eq_ignore_pos`] compares, so it covers them.
pub fn walk_result(module: &ParsedRsModule) -> crate::queries::StructuralResult {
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
pub fn positions(module: &ParsedRsModule) -> Vec<PositionEntry> {
    module.positions.clone()
}

/// Structural equality ignoring positions and comments — two modules are equal
/// when their doc-stripped, whitespace-normalized fingerprints match, so a
/// cosmetic edit lets the resolver in `resolved_items` backdate.
pub fn eq_ignore_pos(a: &ParsedRsModule, b: &ParsedRsModule) -> bool {
    a.structural == b.structural
}
