//! Building a TypeScript service for release.
//!
//! Two steps, driven by `encore_cli`'s TypeScript build strategy:
//!
//! - [`node_modules`] assembles a flat, self-contained `node_modules` directory
//!   holding the runtime dependency closure of the packages kept out of the
//!   bundle (the externals plus hoisted extras), resolved out of whatever the
//!   package manager installed (npm/yarn hoisted trees or pnpm's symlinked
//!   store) and copied as real files.
//! - `bundle` (added alongside the `rolldown` integration) bundles the
//!   service's entrypoints into JavaScript.

pub mod bundle;
pub mod node_modules;

pub use bundle::{BundleError, Bundled, bundle, bundle_with_workers, worker_filename};
pub use node_modules::{AssembleError, Conflict, Report, assemble, unbundleable};
