//! The Go frontend (layer 2), the counterpart of [`crate::ts`]. Pure functions on
//! top of the generic `encore_goparser` AST; the salsa `parse`/`resolved_items`/
//! `positions` queries call into here. Knows nothing about salsa itself.
//!
//! Discovery is package-aware (see [`queries`]): constructor references
//! resolve through the Go semantic layer, with a syntactic fallback for files
//! outside any known module. The rest of the pipeline mirrors TypeScript and
//! feeds the same language-agnostic `module_items` barrier:
//!   * [`parse_module`] → [`ParsedGoModule`] (the flat syntax tree + file id).
//!   * [`walk_module`] → span-free resource summaries + diagnostics (node ids,
//!     not ranges).
//!   * [`positions`] → fresh ranges + docs indexed by `NodeId`.
//!   * [`eq_ignore_pos`] → the span-ignoring structural equality that lets the
//!     resolver skip on cosmetic edits (see [`ids`]).

pub mod config;
pub mod deps;
pub mod embed;
mod env;
pub mod ids;
pub mod labels;
mod litparse;
pub mod parse;
pub mod parseutil;
mod resources;
mod services;
mod walk;

pub use ids::{eq_ignore_pos, positions};
pub use parse::{ParsedGoModule, parse_mirrored, parse_module};
pub mod queries;
pub mod usage;

pub use walk::{walk_module, walk_module_with};
