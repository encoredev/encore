//! Building the dependency index from `go list -deps -json`.
//!
//! `go list` answers, in one subprocess, everything the on-demand dependency
//! layer needs: every package in the app's transitive closure — stdlib
//! included — with its directory, its package-clause name, and its file list
//! *already filtered by build constraints* for the target.
//!
//! Two halves, split so the session layer owns the process and the pure part
//! stays testable:
//!
//! - [`run`] shells out — a plain function for the session layer (which
//!   knows the right toolchain), never called from a query.
//! - [`parse`] decodes the output into [`PkgFacts`] plus the app's own
//!   module table. Pure.
//!
//! The app's own packages are *excluded* from the facts: their source lives
//! in the workspace's mutable inputs, and serving them from disk too would
//! mask edits with stale reads. They come back as [`Output::modules`]
//! instead, which is what the workspace's lexical resolution needs.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use crate::input::{AppModule, FileLoader, PkgFacts};

/// The decoded `go list` output.
#[derive(Debug, Clone, Default)]
pub struct Output {
    /// Dependency and stdlib packages, keyed by import path.
    pub packages: BTreeMap<Arc<str>, PkgFacts>,
    /// The app's own modules — `go list` marks them `Module.Main` — as
    /// (module path, root dir) pairs for the workspace's module table.
    pub modules: Vec<AppModule>,
}

/// Why `go list` could not be run or read.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("running go list: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("go list failed: {stderr}")]
    Failed { stderr: String },
    #[error("decoding go list output: {0}")]
    Decode(#[from] serde_json::Error),
}

/// The `-json=` field list [`parse`] reads. Callers building their own
/// `go list` command (the parse session runs it against a synthesized
/// modfile) must request exactly these, so the command and the decoder
/// cannot drift.
pub const JSON_FIELDS: &str = "ImportPath,Name,Dir,GoFiles,CgoFiles,Module,Standard";

/// Runs `go list -e -deps -json ./...` in `dir` with the given `go` binary.
///
/// A plain function for the session layer: it decides which toolchain's `go`
/// this is (Encore's, not the ambient one) and when to re-run (a
/// `go.mod`/`go.sum` change). Queries never call it. Failure is the
/// caller's to report — an empty index degrades to app-only analysis rather
/// than breaking the parse.
pub fn run(go_binary: &Path, dir: &Path) -> Result<Output, Error> {
    let out = Command::new(go_binary)
        .args([
            "list",
            "-e",
            "-deps",
            &format!("-json={JSON_FIELDS}"),
            "./...",
        ])
        .current_dir(dir)
        .output()?;
    if !out.status.success() {
        return Err(Error::Failed {
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        });
    }
    parse(&out.stdout)
}

/// One package, as `go list -json` prints it. Only the fields the index
/// reads; everything else is skipped.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Entry {
    #[serde(default)]
    import_path: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    dir: String,
    #[serde(default)]
    go_files: Vec<String>,
    /// Files using cgo. Parsed like any other Go source; their `C.foo`
    /// references simply resolve to nothing — a documented limit.
    #[serde(default)]
    cgo_files: Vec<String>,
    #[serde(default)]
    module: Option<EntryModule>,
    #[serde(default)]
    standard: bool,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct EntryModule {
    #[serde(default)]
    path: String,
    #[serde(default)]
    dir: String,
    #[serde(default)]
    main: bool,
}

/// Decodes concatenated `go list -json` objects into the dependency index
/// and the app's module table. Pure — testable without a toolchain.
pub fn parse(output: &[u8]) -> Result<Output, Error> {
    let mut out = Output::default();
    let mut seen_modules: BTreeMap<Arc<str>, Arc<str>> = BTreeMap::new();

    for entry in serde_json::Deserializer::from_slice(output).into_iter::<Entry>() {
        let entry = entry?;
        if entry.import_path.is_empty() || entry.dir.is_empty() {
            continue;
        }

        // The app's own packages: record the module, skip the facts — the
        // workspace's inputs are their source of truth.
        if let Some(module) = &entry.module {
            if module.main {
                if !module.path.is_empty() && !module.dir.is_empty() {
                    seen_modules
                        .entry(Arc::from(module.path.as_str()))
                        .or_insert_with(|| Arc::from(module.dir.as_str()));
                }
                continue;
            }
        } else if !entry.standard {
            // Neither a module nor stdlib: a GOPATH-mode or broken entry;
            // nothing on disk to trust.
            continue;
        }

        let mut go_files: Vec<Arc<str>> = entry
            .go_files
            .iter()
            .chain(&entry.cgo_files)
            // Generated files must not paper over failures (the same rule
            // the legacy loader had for `*encore.gen.go`).
            .filter(|name| !name.ends_with("encore.gen.go"))
            .map(|name| Arc::from(name.as_str()))
            .collect();
        go_files.sort();

        out.packages.insert(
            Arc::from(entry.import_path.as_str()),
            PkgFacts {
                name: Arc::from(entry.name.as_str()),
                dir: Arc::from(entry.dir.as_str()),
                go_files,
                test_go_files: Vec::new(),
                x_test_go_files: Vec::new(),
            },
        );
    }

    out.modules = seen_modules
        .into_iter()
        .map(|(path, dir)| AppModule { path, dir })
        .collect();
    // Longest root first, so nested modules win lexical resolution.
    out.modules
        .sort_by(|a, b| b.dir.len().cmp(&a.dir.len()).then(a.dir.cmp(&b.dir)));
    Ok(out)
}

/// A [`FileLoader`] reading from disk — for dependency and stdlib source,
/// which lives in Go's read-only module cache (and GOROOT) and does not
/// change for the life of a `Toolchain` state.
pub struct DiskLoader;

impl FileLoader for DiskLoader {
    fn read(&self, path: &str) -> Option<Arc<str>> {
        std::fs::read_to_string(path).ok().map(Arc::from)
    }

    fn read_head(&self, path: &str, len: usize) -> Option<Arc<str>> {
        use std::io::Read;
        let mut bytes = Vec::with_capacity(len);
        std::fs::File::open(path)
            .ok()?
            .take(len as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        // Cut back to where the last whole character ends; what is not text
        // is not a Go file.
        match std::str::from_utf8(&bytes) {
            Ok(text) => Some(Arc::from(text)),
            Err(err) if err.error_len().is_none() => Some(Arc::from(
                std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()?,
            )),
            Err(_) => None,
        }
    }

    fn list(&self, dir: &str) -> Option<Vec<Arc<str>>> {
        let mut names: Vec<Arc<str>> = std::fs::read_dir(dir)
            .ok()?
            .flatten()
            // Through a symlink, as Go reads a package's files.
            .filter(|entry| std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file()))
            .filter_map(|entry| entry.file_name().to_str().map(Arc::from))
            .collect();
        names.sort();
        Some(names)
    }
}
