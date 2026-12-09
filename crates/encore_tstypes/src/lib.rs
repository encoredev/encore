//! TypeScript semantics for Encore: modules, names, and declaration types —
//! the resolver and declaration layer of a type checker, minus inference,
//! on salsa.
//!
//! # What this crate is
//!
//! `oxc` is syntax: it turns one module's text into an arena tree and knows
//! nothing else. This crate is the semantic layer above it: what a module
//! exports, what an imported name refers to, and what a *declared type*
//! means once names are resolved and utility types evaluated. It is
//! **Encore-unaware** — nothing here knows what `api()` means — and it is
//! the TypeScript sibling of [`encore_gotypes`], built for the same two
//! consumers (the API Framework analysis, and `encore_parser`'s discovery).
//!
//! # What this crate deliberately is not
//!
//! - **No `typeOf(expr)`.** There is no expression type inference. Every
//!   analysis touches a declaration or an explicit type annotation.
//! - **No type checking.** Assignability and correctness are `tsc`'s job.
//!   This layer resolves; it does not judge.
//! - **No structural resolution of foreign wrapper types.** A resolved type
//!   keeps its [`Named`](ty::TyKind::Named) identity; expansion happens only
//!   when a consumer asks ([`ty::underlying`]). Types whose wire form differs
//!   from their declared shape (Encore's `Header<...>`, `MinLen<...>`
//!   markers) are recognized by the consumer *by module path* and never
//!   expanded — the `option.Option` rule from the Go migration.
//!
//! # The shape of the graph
//!
//! ```text
//!   TsWorkspace(files, roots, toolchain)          ← the input you hold
//!        │                       Toolchain(resolver, loader, epoch)  [HIGH]
//!        ▼                                     │
//!   SourceFile(text)              resolve_specifier / module_text (dep) —
//!        │                        memoized impure reads, epoch-gated
//!        ▼
//!    module_text ──► parse (eager oxc → plain data; exact eq)
//!                      │
//!            ┌─────────┴─────────┐
//!            ▼                   ▼
//!       module_items         positions      fresh every edit
//!       span-free · body-free · BACKDATES
//!            │
//!            ▼
//!     exports / resolution / ty::* — the semantic layer
//! ```
//!
//! # There is no `Db` trait here
//!
//! Every query takes `db: &dyn salsa::Database`, exactly like
//! `encore_gotypes`: consumers reach these queries by plain trait upcasting.

pub mod docs;
pub mod file;
pub mod input;
pub mod items;
pub mod lower;
pub mod names;
pub mod testing;
pub mod ty;

pub use docs::DocComments;
pub use file::{ModuleOrigin, TsModule, module_items, module_text, parse, positions};
pub use input::{FileLoader, Loader, ModuleResolver, Resolver, SourceFile, Toolchain, TsWorkspace};
pub use items::{
    Decl, DeclKey, DeclKind, EnumMember, EnumValue, FieldDef, FieldName, ItemTree, Keyword, Lit,
    ObjectShape, Range, RefName, TypeExpr, TypeParam,
};
pub use lower::{lower_object_shape, lower_type};
pub use names::{
    Def, ExportMap, Resolution, app_module, module_exports, resolve_module, resolve_specifier,
    resolve_type_name,
};
pub use ty::{
    Basic, Binding, Env, Invalid, ObjectTy, Ty, TyField, TyKind, TyTupleElem, concrete,
    resolve_type_expr, type_of_def, underlying,
};
