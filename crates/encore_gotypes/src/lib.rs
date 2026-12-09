//! Go semantics for Encore: packages, names, declaration types, and constants —
//! `go/parser` → `go/types`, minus inference, on salsa.
//!
//! # What this crate is
//!
//! [`encore_goparser`] is syntax: it turns one file's bytes into a flat syntax tree
//! and knows nothing else. This crate is the semantic layer above it: which
//! files form a package, what a package declares, what an identifier refers to,
//! what a declaration's type is, and what a constant's value is. It is
//! **Encore-unaware** — nothing here knows what an Encore resource is — and
//! `encore_parser`'s Infra SDK discovery builds on it.
//!
//! # What this crate deliberately is not
//!
//! - **No `TypeOf(expr)`.** There is no expression type inference, anywhere.
//!   Every analysis Encore performs touches a *declaration* or an explicit type
//!   argument, never an inferred expression type. Function bodies get name
//!   resolution only.
//! - **No dataflow.** An object is its package-level declaration; a reference
//!   to it is classified by syntactic shape, never followed through
//!   assignments.
//! - **No type checking.** Assignability, convertibility and interface
//!   satisfaction are the Go compiler's job. This layer resolves; it does not
//!   judge. It reports no type errors.
//!
//! # The shape of the graph
//!
//! ```text
//!   GoWorkspace(files, modules, parse_tests, toolchain)   ← the input you hold
//!        │                          Toolchain(packages, loader, build_ctx, epoch)
//!        │  (per app file)                     │              [all HIGH durability]
//!        ▼                                     ▼
//!   SourceFile(text)                     dep_file_text      impure · read once per
//!        │                                     │            toolchain · no disk on
//!        └────────────────┬────────────────────┘            the edit loop
//!                         ▼
//!                     file_text
//!                         │
//!                       parse ──► ParseResult      exact eq · re-runs every edit
//!                         │
//!      ┌───────────┬──────┴──────┬──────────────┬─────────────┐
//!      ▼           ▼             ▼              ▼             ▼
//!  structure   positions     doc_index     pragma_index  file_header
//!  (ignores    DefKey→range  DefKey→doc    DefKey→`//x:y` pkg clause ·
//!  spans+      cheap, fresh  cheap, fresh  lines · cheap  imports ·
//!  comments →  every edit    every edit    fresh, back-   //go:build —
//!  BACKDATES)      │             │         dates when     by value,
//!      │           │             │         unchanged      backdates
//!      ▼           │             │              │             ▼
//!  item_tree ──────┴─────────────┴──────────────┴─►  app_packages ──► Package<'db>
//!  span-free · body-free ·
//!  BACKDATES on body edits
//! ```
//!
//! The invariant everything is built around: **`item_tree` contains no
//! statements and no positions, so a function body edit re-runs no semantic
//! query, anywhere.** Positions come only from [`positions`]; doc text only
//! from [`doc_index`]; `//x:y` pragma lines only from [`pragma_index`] —
//! each its own dependency edge, so a doc-prose edit does not re-run
//! directive discovery, and adding `//encore:api` does not re-run the
//! lowering.
//!
//! # There is no `Db` trait here
//!
//! Every query takes `db: &dyn salsa::Database`. A `Db` trait would add
//! nothing (the house pattern — `encore_parser`'s own trait is deliberately
//! empty), and would force an `impl` in every consumer's database file, whose
//! stated invariant is that adding a language never touches it. Consumers
//! reach these queries by plain trait upcasting: `&dyn encore_parser::Db`
//! coerces to `&dyn salsa::Database`.

pub mod body;
pub mod consts;
pub mod defs;
pub mod file;
pub mod golist;
pub mod input;
pub mod items;
pub mod names;
pub mod pkg;
pub mod testing;
pub mod ty;

pub use body::{IdentKind, IdentOccurrence, body_names};
pub use consts::{ConstError, ConstValue, const_value, eval_in as eval_const_in};
pub use defs::{Def, MethodIndex, PackageScope, method_index, package_defs, package_scope};
pub use file::{FileHeader, FileOrigin, GoFile, file_header, file_text, parse, structure};
pub use golist::DiskLoader;
pub use input::{
    AppModule, BuildContext, DepModule, FileLoader, GoWorkspace, Loader, ModuleGraph, PkgFacts,
    SourceFile, Toolchain,
};
pub use items::{
    DefKey, DefKind, ItemTree, Range, doc_index, field_doc_index, item_tree, lower_go_const_expr,
    lower_go_type_expr, positions, pragma_index,
};
pub use names::{
    FileImports, FileScope, Resolution, external_import_paths, file_imports, file_scope,
    is_app_import, package_by_path, package_imports, package_name, resolve_name, resolve_qualified,
};
pub use pkg::{Package, PkgVariant, app_dirs, app_packages, dep_package};
pub use ty::{
    Basic, Field, IfaceMethod, Interface, Invalid, Method, Signature, Ty, TyCtx, TyKind, def_type,
    lower_type_expr_in, method_set, own_fields, promoted_fields, substitute, underlying,
};
