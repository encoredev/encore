//! Bundle a TypeScript service's entrypoints into JavaScript with the
//! [`rolldown`] bundler.
//!
//! Encore drives the bundle itself (rather than a user `npm run build`): the
//! entrypoints are bundled to ESM under the output directory, and the packages
//! named in `external` are left as bare runtime imports — those, plus anything
//! rolldown can't bundle, are what the assembled `node_modules` provides.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rolldown::{BundlerBuilder, BundlerOptions, InputItem, IsExternal, OutputFormat, Platform};

/// The fixed output filename for a single-entrypoint bundle. `.mjs` so Node runs
/// it as ESM without a `package.json` `type: module`; a constant name so the
/// container entrypoint (`node <this>`) is knowable without inspecting rolldown's
/// output.
pub const SINGLE_ENTRY_FILENAME: &str = "encore.main.mjs";

/// The globals of a CommonJS module an ES module lacks, and what a bundle
/// reads them as: its own file and directory, as `import.meta` gives them
/// (Node 20.11+, Bun). Only a free reference is replaced; a module that
/// declares a `__dirname` of its own keeps it.
const COMMONJS_GLOBALS: [(&str, &str); 2] = [
    ("__dirname", "import.meta.dirname"),
    ("__filename", "import.meta.filename"),
];

/// A failure bundling a TypeScript service.
#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    #[error(
        "no entrypoint found for the TypeScript service at {0}; \
         set its \"entry\" in encore.service.json"
    )]
    NoEntrypoint(PathBuf),
    #[error("rolldown failed to bundle: {0}")]
    Build(String),
}

/// Bundle `entrypoints` (relative to `service_root`) into `out_dir` as ESM.
///
/// `external` names bare package specifiers — matched together with their
/// subpath imports (`pkg` and `pkg/...`) — to keep as runtime imports
/// (satisfied by the assembled `node_modules`). When `entrypoints` is empty, a
/// conventional entry is detected from `package.json` (`module`/`main`) or
/// common filenames.
///
/// Returns the single entry output filename ([`SINGLE_ENTRY_FILENAME`]) when the
/// service has exactly one entrypoint — the knowable container entrypoint — or
/// `None` when there are several (an ambiguous entrypoint, so `.mjs`-per-name
/// outputs are emitted and the caller must be told the entrypoint explicitly).
pub async fn bundle(
    service_root: &Path,
    out_dir: &Path,
    entrypoints: &[String],
    external: &[String],
) -> Result<Option<String>, BundleError> {
    let input = resolve_entrypoints(service_root, entrypoints)?;
    let single_entry = input.len() == 1;
    let entry_filenames = if single_entry {
        SINGLE_ENTRY_FILENAME.to_string()
    } else {
        "[name].mjs".to_string()
    };
    write_bundle(service_root, out_dir, input, entry_filenames, external).await?;
    Ok(single_entry.then(|| SINGLE_ENTRY_FILENAME.to_string()))
}

/// What [`bundle_with_workers`] wrote: the output file of the service's own
/// entry, when it has exactly one, and of each Worker's, by name.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Bundled {
    pub main: Option<String>,
    pub workers: std::collections::BTreeMap<String, String>,
}

/// The output file of the Worker `name`'s entry, beside the service's own:
/// `encore.worker.<name>.mjs`.
pub fn worker_filename(name: &str) -> String {
    format!("encore.worker.{name}.mjs")
}

/// [`bundle`], with the entries of a service's Workers (parser ADR 0014) in
/// the same bundle, sharing its chunks: `workers` are each Worker's name and
/// its entry, relative to `service_root`. `entrypoints` are the service's own,
/// detected when empty, as [`bundle`] takes them; `None` for a service with no
/// main process, which bundles its Workers' alone.
pub async fn bundle_with_workers(
    service_root: &Path,
    out_dir: &Path,
    entrypoints: Option<&[String]>,
    workers: &[(String, String)],
    external: &[String],
) -> Result<Bundled, BundleError> {
    let mut input = match entrypoints {
        Some(entrypoints) => resolve_entrypoints(service_root, entrypoints)?,
        None => Vec::new(),
    };
    // One of the service's own is named as a lone entry is, the rest after
    // their files.
    let main = (input.len() == 1).then(|| SINGLE_ENTRY_FILENAME.to_string());
    if main.is_some() {
        input[0].name = Some(SINGLE_ENTRY_FILENAME.trim_end_matches(".mjs").to_string());
    }
    let mut bundled = Bundled {
        main,
        ..Default::default()
    };
    for (name, entry) in workers {
        let filename = worker_filename(name);
        input.push(InputItem {
            name: Some(filename.trim_end_matches(".mjs").to_string()),
            ..input_item(entry)
        });
        bundled.workers.insert(name.clone(), filename);
    }
    write_bundle(
        service_root,
        out_dir,
        input,
        "[name].mjs".to_string(),
        external,
    )
    .await?;
    Ok(bundled)
}

/// Bundles `input` into `out_dir` as ESM, naming each entry's output file
/// with `entry_filenames`.
///
/// CommonJS modules in the bundle keep working: rolldown gives their
/// `require()` one made with `createRequire`, and [`COMMONJS_GLOBALS`] gives
/// them `__dirname` and `__filename`, which an ES module has no such globals
/// for.
async fn write_bundle(
    service_root: &Path,
    out_dir: &Path,
    input: Vec<InputItem>,
    entry_filenames: String,
    external: &[String],
) -> Result<(), BundleError> {
    let options = BundlerOptions {
        input: Some(input),
        cwd: Some(service_root.to_path_buf()),
        dir: Some(out_dir.to_string_lossy().into_owned()),
        platform: Some(Platform::Node),
        format: Some(OutputFormat::Esm),
        entry_filenames: Some(entry_filenames.into()),
        external: (!external.is_empty()).then(|| external_matcher(external.to_vec())),
        define: Some(
            COMMONJS_GLOBALS
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect(),
        ),
        ..Default::default()
    };

    let mut bundler = BundlerBuilder::default()
        .with_options(options)
        .build()
        .map_err(|e| BundleError::Build(format!("{e:?}")))?;
    bundler
        .write()
        .await
        .map_err(|e| BundleError::Build(format!("{e:?}")))?;
    Ok(())
}

/// Build an [`IsExternal`] matching each package name and its subpath imports
/// (`pkg` and `pkg/...`), and its modules for a runtime's own (`bun:sqlite`
/// for `bun`). Rolldown's plain string patterns match the specifier exactly,
/// which would leave subpath imports (e.g. `@encore.dev/sdk/storage/postgres`
/// for an external `@encore.dev/sdk`) to be bundled.
fn external_matcher(packages: Vec<String>) -> IsExternal {
    IsExternal::Fn(Some(Arc::new(move |specifier, _importer, _is_resolved| {
        let external = packages.iter().any(|pkg| {
            specifier
                .strip_prefix(pkg.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', ':']))
        });
        Box::pin(std::future::ready(Ok(external)))
    })))
}

/// Turn configured entrypoints into rolldown inputs, or detect one.
fn resolve_entrypoints(
    service_root: &Path,
    entrypoints: &[String],
) -> Result<Vec<InputItem>, BundleError> {
    if !entrypoints.is_empty() {
        return Ok(entrypoints.iter().map(|e| input_item(e)).collect());
    }
    if let Some(entry) = detect_entrypoint(service_root) {
        return Ok(vec![input_item(&entry)]);
    }
    Err(BundleError::NoEntrypoint(service_root.to_path_buf()))
}

/// Build an [`InputItem`] from a specifier, ensuring it's treated as a relative
/// path (not a bare `node_modules` specifier).
fn input_item(spec: &str) -> InputItem {
    let import = if spec.starts_with('.') || spec.starts_with('/') {
        spec.to_string()
    } else {
        format!("./{spec}")
    };
    InputItem { name: None, import }
}

/// Detect a conventional entrypoint: `package.json`'s `module`/`main`, then a
/// handful of common filenames. Returns a path relative to `service_root`.
fn detect_entrypoint(service_root: &Path) -> Option<String> {
    if let Ok(text) = std::fs::read_to_string(service_root.join("package.json"))
        && let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&text)
    {
        for field in ["module", "main"] {
            if let Some(entry) = pkg.get(field).and_then(|v| v.as_str())
                && service_root.join(entry).exists()
            {
                return Some(entry.to_string());
            }
        }
    }
    ["index.ts", "index.js", "src/index.ts", "main.ts", "main.js"]
        .into_iter()
        .find(|c| service_root.join(c).exists())
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A service whose own entry and Worker share a module.
    fn service() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write("shared.ts", "export const greeting: string = 'hello';\n");
        write(
            "index.ts",
            "import { greeting } from './shared';\nconsole.log(greeting, 'server');\n",
        );
        write(
            "worker.ts",
            "import { greeting } from './shared';\nconsole.log(greeting, 'worker');\n",
        );
        dir
    }

    #[tokio::test]
    async fn a_services_workers_are_bundled_beside_its_own_entry() {
        let root = service();
        let out = tempfile::tempdir().unwrap();
        let workers = [("indexer".to_string(), "worker.ts".to_string())];
        let bundled = bundle_with_workers(root.path(), out.path(), Some(&[]), &workers, &[])
            .await
            .unwrap();
        assert_eq!(bundled.main.as_deref(), Some(SINGLE_ENTRY_FILENAME));
        assert_eq!(
            bundled.workers,
            [(
                "indexer".to_string(),
                "encore.worker.indexer.mjs".to_string()
            )]
            .into()
        );
        let main = std::fs::read_to_string(out.path().join(SINGLE_ENTRY_FILENAME)).unwrap();
        assert!(main.contains("server"), "{main}");
        let worker = std::fs::read_to_string(out.path().join(worker_filename("indexer"))).unwrap();
        assert!(worker.contains("worker"), "{worker}");
    }

    /// A CommonJS service: its entry `require()`s a module that reads the
    /// CommonJS globals, and an ES module that declares its own `__dirname`.
    fn commonjs_service() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write("package.json", r#"{ "name": "app", "main": "index.js" }"#);
        write(
            "paths.js",
            "module.exports = { dir: __dirname, file: __filename };\n",
        );
        write(
            "own.ts",
            "import { fileURLToPath } from 'node:url';\n\
             import { dirname } from 'node:path';\n\
             const __dirname = dirname(fileURLToPath(import.meta.url));\n\
             export const own = __dirname;\n",
        );
        write(
            "index.js",
            "const paths = require('./paths');\n\
             const { own } = require('./own');\n\
             console.log(JSON.stringify({ ...paths, own }));\n",
        );
        dir
    }

    #[tokio::test]
    async fn a_commonjs_module_reads_its_globals_from_import_meta() {
        let root = commonjs_service();
        let out = tempfile::tempdir().unwrap();
        bundle(root.path(), out.path(), &[], &[]).await.unwrap();
        let main = out.path().join(SINGLE_ENTRY_FILENAME);
        let text = std::fs::read_to_string(&main).unwrap();
        assert!(text.contains("dir: import.meta.dirname"), "{text}");
        assert!(text.contains("file: import.meta.filename"), "{text}");

        // Run it where Node is installed: an ES module has no `__dirname`, so
        // the bundle would throw a ReferenceError without the replacement.
        let Ok(run) = std::process::Command::new("node").arg(&main).output() else {
            return;
        };
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let printed: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
        let out_dir = out.path().canonicalize().unwrap();
        assert_eq!(printed["dir"], out_dir.to_string_lossy().as_ref());
        assert_eq!(
            printed["file"],
            out_dir
                .join(SINGLE_ENTRY_FILENAME)
                .to_string_lossy()
                .as_ref()
        );
        // The module's own `__dirname` is its own, not replaced.
        assert_eq!(printed["own"], printed["dir"]);
    }

    #[tokio::test]
    async fn a_service_without_a_main_process_bundles_its_workers_alone() {
        let root = service();
        let out = tempfile::tempdir().unwrap();
        let workers = [("indexer".to_string(), "worker.ts".to_string())];
        let bundled = bundle_with_workers(root.path(), out.path(), None, &workers, &[])
            .await
            .unwrap();
        assert_eq!(bundled.main, None);
        assert!(out.path().join(worker_filename("indexer")).is_file());
        assert!(!out.path().join(SINGLE_ENTRY_FILENAME).exists());
    }
}
