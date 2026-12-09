//! The Python frontend (layer 2), the counterpart of [`crate::go`],
//! [`crate::ts`], and [`crate::rs`]. Pure functions on top of ruff's typed AST; the
//! salsa `parse`/`resolved_items`/`positions` queries call into here. Knows nothing
//! about salsa itself.
//!
//! Like Go/TypeScript (and unlike Rust's syn) the ruff tree is `Send + Sync`, but
//! we still follow the `rs` eager-reduce shape: [`parse_module`] runs the whole
//! language pipeline up front and reduces it to [`ParsedPyModule`], a plain data
//! bundle; the queries below just read from it:
//!   * [`parse_module`] → [`ParsedPyModule`] (summaries + positions + body + hash).
//!   * [`walk_module`] → the precomputed span-free summaries + diagnostics.
//!   * [`positions`] → the precomputed ranges indexed by `NodeId`.
//!   * [`eq_ignore_pos`] → the location-ignoring structural equality (ruff's
//!     `ComparableStmt`) that lets the resolver skip on cosmetic edits.
//!
//! Resources are declared as module-level assignments whose value is a constructor
//! call resolving (through the file's imports) to `encore.<module>.<Type>(...)`,
//! e.g. `DB = postgres.Database("hello", migrations="./migrations")`. This is the
//! Pythonic analogue of Go's `pubsub.NewTopic("name", cfg)`, with the config passed
//! as keyword arguments.

pub mod config;
pub mod deps;
pub mod ids;
pub mod labels;
mod litparse;
pub mod parse;
mod parseutil;
mod perms;
mod resources;
pub mod usage;
pub mod uses;
mod walk;

pub use parse::{ParsedPyModule, parse_module};

use crate::ir::{DiagDescriptor, PositionEntry, ResourceSummary};

/// The span-free resource summaries + diagnostics discovered in `module`,
/// precomputed during [`parse_module`].
pub fn walk_module(module: &ParsedPyModule) -> (Vec<ResourceSummary>, Vec<DiagDescriptor>) {
    (module.summaries.clone(), module.diagnostics.clone())
}

/// Everything the walk found in `module`, precomputed during [`parse_module`]:
/// resources, diagnostics, `named` Binds and usage candidates. Derived from the
/// body, so [`eq_ignore_pos`] (which compares the body) covers it.
pub fn walk_result(module: &ParsedPyModule) -> crate::queries::StructuralResult {
    crate::queries::StructuralResult {
        summaries: module.summaries.clone(),
        diagnostics: module.diagnostics.clone(),
        named_binds: module.named_binds.clone(),
        usage_candidates: module.usage_candidates.clone(),
        service_refs: module.service_refs.clone(),
        env_reads: module.env_reads.clone(),
    }
}

/// The fresh source ranges for `module`, precomputed during [`parse_module`] and
/// indexed by [`NodeId`](crate::ir::NodeId).
pub fn positions(module: &ParsedPyModule) -> Vec<PositionEntry> {
    module.positions.clone()
}

/// Structural equality ignoring positions and trivia — two modules are equal when
/// their bodies compare equal under ruff's [`ComparableStmt`], so a cosmetic edit
/// lets the resolver in `resolved_items` backdate.
pub fn eq_ignore_pos(a: &ParsedPyModule, b: &ParsedPyModule) -> bool {
    use ruff_python_ast::comparable::ComparableStmt;
    a.body.len() == b.body.len()
        && a.body
            .iter()
            .map(ComparableStmt::from)
            .eq(b.body.iter().map(ComparableStmt::from))
}
