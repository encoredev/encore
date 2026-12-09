//! The salsa inputs: the app's own TypeScript source, and everything
//! outside it.
//!
//! Three inputs, three rates of change — the TypeScript mirror of
//! `encore_gotypes::input`:
//!
//! - [`SourceFile`] — one app TypeScript file. Its `text` is what an edit
//!   sets, so it is the LOW-durability ground truth.
//! - [`TsWorkspace`] — the file set and the app roots. The one input a
//!   consumer holds.
//! - [`Toolchain`] — the module-resolution seam (Node's algorithm, run by
//!   `oxc_resolver` in the session layer) and the read seam for
//!   `node_modules` source. Everything on it is HIGH durability and set
//!   together as one session event: a dependency change *always* means the
//!   session re-ran installation/resolution, so `resolver`, `loader` and
//!   `epoch` move in lockstep.
//!
//! # Why resolution and dependency reads are not inputs
//!
//! Salsa inputs must not be created inside tracked queries. Module
//! resolution results and dependency file reads are *memoized impure
//! queries* over [`Toolchain`] — sound because installed packages don't
//! change under a running session without a watcher event on the lockfile
//! or `node_modules`, which bumps `epoch` and replaces the whole
//! [`Toolchain`] state. This is the same contract `encore_gotypes` uses for
//! `go list` and the Go module cache.

use std::fmt;
use std::sync::Arc;

/// One TypeScript source file belonging to the app — the mutable ground
/// truth, mirrored from the consumer's own file inputs.
#[salsa::input(debug)]
pub struct SourceFile {
    /// The file's path as the workspace names it, '/'-separated and
    /// canonical. Used for module identity and relative-import resolution.
    #[returns(ref)]
    pub path: Arc<str>,
    /// The file's contents. The field an edit sets.
    #[returns(ref)]
    pub text: Arc<str>,
    /// Stable id, assigned by the consumer, used to hand positions back
    /// without salsa types. Never reused across files.
    pub file_id: u32,
}

/// The app's own TypeScript source: the file set plus the app roots. The one
/// input you hold; everything else is reached through it.
#[salsa::input(debug)]
pub struct TsWorkspace {
    /// The toolchain state, carried here so every query reaches it without a
    /// second parameter.
    pub toolchain: Toolchain,
    /// Every app TypeScript file, in canonical path order.
    #[returns(ref)]
    pub files: Vec<SourceFile>,
    /// The app's root directories (where its own source lives), longest
    /// first. A resolved module under a root is an app module; anything else
    /// is a dependency module read through the loader.
    #[returns(ref)]
    pub roots: Vec<Arc<str>>,
}

/// Everything outside the app: module resolution and the read seam for
/// dependency source.
#[salsa::input(debug)]
pub struct Toolchain {
    /// Resolves an import specifier from an importing directory to a file
    /// path — Node's resolution algorithm (relative paths, `node_modules`,
    /// package.json `exports`/`types`, tsconfig paths), run by
    /// `oxc_resolver` in the session layer.
    ///
    /// INVARIANT: for a fixed `Toolchain` state, resolution of the same
    /// (dir, specifier) pair returns the same answer. The session bumps
    /// `epoch` on any watcher event under `node_modules`, a lockfile, or a
    /// tsconfig, replacing this state.
    #[returns(ref)]
    pub resolver: Resolver,
    /// Reads a dependency file's text (a module outside the app roots).
    /// Same invariant and epoch contract as `resolver`.
    #[returns(ref)]
    pub loader: Loader,
    /// Bumped whenever anything under a dependency root may have changed.
    /// Resolution/read queries read it, which is what makes a bump re-run.
    pub epoch: u64,
}

/// The module-resolution seam. A newtype so the input field has a `Debug`
/// and so tests can drop in an in-memory implementation.
#[derive(Clone)]
pub struct Resolver(pub Arc<dyn ModuleResolver>);

impl fmt::Debug for Resolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Resolver(..)")
    }
}

/// Resolves an import specifier to the file that declares the module.
///
/// Implementations: `oxc_resolver` over the real filesystem in the session
/// layer, an in-memory map in tests.
pub trait ModuleResolver: Send + Sync + 'static {
    /// The resolved file path (as the workspace names it) for importing
    /// `specifier` from the directory `importer_dir`, or `None` if it does
    /// not resolve. Failure is not an error here: an unresolvable import
    /// resolves to nothing and the *consumer* reports it at the import site.
    fn resolve(&self, importer_dir: &str, specifier: &str) -> Option<Arc<str>>;
}

/// The read seam for source outside the workspace.
#[derive(Clone)]
pub struct Loader(pub Arc<dyn FileLoader>);

impl fmt::Debug for Loader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Loader(..)")
    }
}

/// Reads a dependency file's text. Implementations: a disk reader in the
/// session layer, an in-memory map in tests.
pub trait FileLoader: Send + Sync + 'static {
    /// The text at `path`, or `None` if unreadable. Failure is not an error:
    /// a module whose source cannot be read declares nothing, and the
    /// consumer reports it at whatever imported the module.
    fn read(&self, path: &str) -> Option<Arc<str>>;
}

// `Resolver`/`Loader` hold `Arc<dyn ...>`, which cannot derive
// `salsa::Update`; pointer identity is the right "did it change" answer —
// the session swaps the whole Toolchain state when anything changes.
unsafe impl salsa::Update for Resolver {
    unsafe fn maybe_update(old_pointer: *mut Self, new_value: Self) -> bool {
        let old = unsafe { &mut *old_pointer };
        if Arc::ptr_eq(&old.0, &new_value.0) {
            false
        } else {
            old.0 = new_value.0;
            true
        }
    }
}

unsafe impl salsa::Update for Loader {
    unsafe fn maybe_update(old_pointer: *mut Self, new_value: Self) -> bool {
        let old = unsafe { &mut *old_pointer };
        if Arc::ptr_eq(&old.0, &new_value.0) {
            false
        } else {
            old.0 = new_value.0;
            true
        }
    }
}
