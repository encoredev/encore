//! What a validation run's suite is made of, besides its test file: the
//! files that make a directory outside the app's a system test suite of it,
//! in each language.
//!
//! The suite is in an overlay (`<app>/.encore/validations/<id>`), which the
//! app's parse takes in but its walk never finds. Nothing is written into
//! the app's own files. Each language builds the test the way the app's own
//! suites build, from what the app already has:
//!
//! - **Go**: a module of its own (`module validation`), as a directory under
//!   `.encore` can be no package of the app's module (Go refuses an import
//!   path with a dot-led element). It requires and replaces what the app's
//!   module does, with the app's `go.sum`. It is in no `go.work`: the modules
//!   of the app's are replaced with their directories.
//! - **TypeScript**: the app's own test runner, from its `node_modules`,
//!   with Encore's adapter for it: vitest if the app has it, else Bun's
//!   runner if the app runs on Bun, else Node's. Imports resolve from the
//!   overlay up to the app's packages.
//! - **Python**: pytest in the environment of the app's Python project
//!   (`uv run --project`, or its `.venv`), through the runner `encore test`
//!   uses for Python.
//! - **Rust**: a crate of its own, outside any workspace, with the
//!   dependencies of the app's Rust services, the app's `Cargo.lock`, and
//!   the app's target directory, so that what the app has built is built.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use encore_parser::AppMetadata;
use encore_parser::ir::{ServiceLang, SuiteData};

/// What a suite is asked to be.
pub(crate) struct Ask<'a> {
    /// The app's directory, canonical.
    pub app_root: &'a Path,
    /// The suite's directory: the overlay.
    pub dir: &'a Path,
    /// The suite's name.
    pub name: &'a str,
    pub lang: ServiceLang,
    /// The test file's contents.
    pub code: &'a str,
    pub data: SuiteData,
    /// The TypeScript runner asked for: `vitest`, `bun` or `node`; `None`
    /// picks the app's.
    pub runner: Option<&'a str>,
    /// What the app's parse found.
    pub meta: &'a AppMetadata,
    /// The app's own Go modules.
    pub go_modules: &'a [PathBuf],
}

/// What [`write`] wrote.
pub(crate) struct Written {
    /// The test file, in the overlay.
    pub file: PathBuf,
    /// What the test command is run with, beside what `encore test` gives
    /// it.
    pub env: Vec<(String, String)>,
    /// What the run's reader should know of how the test is run.
    pub notes: Vec<String>,
}

/// The test file's name in each language: one its runner finds.
pub(crate) fn file_name(lang: ServiceLang) -> &'static str {
    match lang {
        ServiceLang::Go => "validation_test.go",
        ServiceLang::TypeScript => "validation.test.ts",
        ServiceLang::Python => "test_validation.py",
        ServiceLang::Rust => "src/lib.rs",
    }
}

/// Writes the suite `ask` describes into its directory, which must not
/// exist yet.
pub(crate) fn write(ask: &Ask<'_>) -> Result<Written, String> {
    std::fs::create_dir_all(ask.dir).map_err(|e| format!("create {}: {e}", ask.dir.display()))?;
    let file = ask.dir.join(file_name(ask.lang));
    let mut written = Written {
        file: file.clone(),
        env: Vec::new(),
        notes: Vec::new(),
    };
    // The suite's manifest names its language: the overlay has no project
    // file the parse reads to tell it from.
    let mut manifest = serde_json::json!({
        "name": ask.name,
        "lang": ask.lang.as_str(),
    });
    if ask.data == SuiteData::Shared {
        manifest["data"] = serde_json::json!("shared");
    }
    match ask.lang {
        ServiceLang::Go => go(ask, &mut written)?,
        ServiceLang::TypeScript => manifest["test"] = typescript(ask, &mut written)?,
        ServiceLang::Python => manifest["test"] = python(ask, &mut written)?,
        ServiceLang::Rust => rust(ask, &mut written)?,
    }
    put(&file, ask.code)?;
    put(
        &ask.dir.join("encore.systest.json"),
        &serde_json::to_string_pretty(&manifest).unwrap_or_default(),
    )?;
    Ok(written)
}

fn put(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    std::fs::write(path, contents).map_err(|e| format!("write {}: {e}", path.display()))
}

fn custom(cmd: Vec<String>) -> serde_json::Value {
    serde_json::json!({ "type": "custom", "cmd": cmd })
}

// ---- Go -----------------------------------------------------------------

/// The module path of a Go validation suite: its test file imports its
/// generated clients as `validation/encore_gen/clients/<service><entry>`.
pub(crate) const GO_MODULE: &str = "validation";

fn go(ask: &Ask<'_>, written: &mut Written) -> Result<(), String> {
    let Some(app_module) = ask
        .go_modules
        .iter()
        .find(|dir| ask.app_root.starts_with(dir) || dir.starts_with(ask.app_root))
        .or(ask.go_modules.first())
    else {
        return Err(
            "no go.mod found in the app; Go validation tests require a Go module".to_string(),
        );
    };
    let app_mod = read_go_file(&app_module.join("go.mod"))?;
    let work = std::env::var_os("GOWORK");
    let work = match encore_lib::gomod::find_go_work(app_module, work.as_deref()) {
        Some(path) => Some(GoWork::read(&path)?),
        None => None,
    };
    put(
        &ask.dir.join("go.mod"),
        &go_mod(&app_module.join("go.mod"), &app_mod, work.as_ref()),
    )?;
    // The app's checksums: the module requires what the app's does. A
    // workspace's are its modules' and its own.
    let mut sums = vec![app_module.join("go.sum")];
    if let Some(work) = &work {
        sums.push(work.path.with_file_name("go.work.sum"));
        sums.extend(work.modules.iter().map(|m| m.dir.join("go.sum")));
    }
    let mut sum = String::new();
    for path in sums {
        let Ok(lines) = std::fs::read_to_string(path) else {
            continue;
        };
        sum.push_str(&lines);
        if !sum.is_empty() && !sum.ends_with('\n') {
            sum.push('\n');
        }
    }
    if !sum.is_empty() {
        put(&ask.dir.join("go.sum"), &sum)?;
    }
    // The suite is below the app, whose `go.work`, if it has one, doesn't use
    // the suite's module: the go command would refuse to build it there.
    written.env.push(("GOWORK".to_string(), "off".to_string()));
    Ok(())
}

fn read_go_file(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))
}

/// An app's `go.work`, and the modules it uses.
struct GoWork {
    path: PathBuf,
    contents: String,
    modules: Vec<WorkModule>,
}

struct WorkModule {
    /// The module's path.
    path: String,
    dir: PathBuf,
    /// Its `go.mod`.
    go_mod: String,
}

impl GoWork {
    fn read(path: &Path) -> Result<Self, String> {
        let contents = read_go_file(path)?;
        let base = path.parent().unwrap_or(Path::new(""));
        let modules = encore_lib::gomod::work_uses(&contents)
            .into_iter()
            .filter_map(|dir| {
                let dir = encore_lib::paths::normalize(&base.join(dir));
                let go_mod = std::fs::read_to_string(dir.join("go.mod")).ok()?;
                Some(WorkModule {
                    path: encore_lib::gomod::module_path(&go_mod)?.into_owned(),
                    dir,
                    go_mod,
                })
            })
            .collect();
        Ok(Self {
            path: path.to_path_buf(),
            contents,
            modules,
        })
    }

    /// The replacements that resolve a module outside the workspace as one in
    /// it: each of its modules with its directory, then what the `go.work`
    /// replaces and what its modules do, the first of each module's and
    /// version's, as the `go.work`'s win.
    fn replaces(&self) -> Vec<String> {
        let mut replaces: Vec<String> = self
            .modules
            .iter()
            .map(|m| encore_lib::gomod::replace_with_dir(&m.path, &m.dir))
            .collect();
        let others = encore_lib::gomod::absolute_replaces(&self.path, &self.contents)
            .into_iter()
            .chain(self.modules.iter().flat_map(|m| {
                encore_lib::gomod::absolute_replaces(&m.dir.join("go.mod"), &m.go_mod)
            }));
        for replace in others {
            let from = replaced(&replace);
            let module = from.split(' ').next().unwrap_or_default().trim_matches('"');
            // A module of the workspace is never replaced in it.
            let used = self.modules.iter().any(|m| m.path == module);
            if !used && !replaces.iter().any(|seen| replaced(seen) == from) {
                replaces.push(replace);
            }
        }
        replaces
    }
}

/// What a `replace` line replaces: `module [version]`.
fn replaced(replace: &str) -> &str {
    replace.split(" => ").next().unwrap_or(replace)
}

/// The `go.mod` of a Go validation suite: the app's `go` and `toolchain`
/// lines, its requirements and its replacements (what puts a build of Encore
/// whose SDK isn't published on its own SDK, say), under a module of its own.
/// `app_path` is the app's `go.mod`, which a replacement's relative directory
/// is relative to: it is made absolute, as the suite is elsewhere. Where the
/// app's module is in a `go.work`, `work`, its replacements are the
/// workspace's ([`GoWork::replaces`]).
fn go_mod(app_path: &Path, app_mod: &str, work: Option<&GoWork>) -> String {
    let mut out = format!("module {GO_MODULE}\n\n");
    let mut in_block: Option<&str> = None;
    let mut requires: Vec<String> = Vec::new();
    for line in app_mod.lines() {
        let trimmed = line.trim();
        if let Some(block) = in_block {
            if trimmed == ")" {
                in_block = None;
            } else if block == "require" && !trimmed.is_empty() && !trimmed.starts_with("//") {
                requires.push(trimmed.to_string());
            }
            continue;
        }
        if trimmed.starts_with("go ") || trimmed.starts_with("toolchain ") {
            out.push_str(trimmed);
            out.push('\n');
        } else if let Some(rest) = trimmed.strip_prefix("require") {
            let rest = rest.trim();
            if rest == "(" {
                in_block = Some("require");
            } else if !rest.is_empty() {
                requires.push(rest.to_string());
            }
        } else if trimmed.ends_with('(') {
            // Another block: replace, exclude, retract, tool.
            in_block = Some("other");
        }
    }
    if !requires.is_empty() {
        out.push_str("\nrequire (\n");
        for require in requires {
            out.push('\t');
            out.push_str(&require);
            out.push('\n');
        }
        out.push_str(")\n");
    }
    let replaces = match work {
        Some(work) => work.replaces(),
        None => encore_lib::gomod::absolute_replaces(app_path, app_mod),
    };
    if !replaces.is_empty() {
        out.push_str("\nreplace (\n");
        for replace in replaces {
            out.push('\t');
            out.push_str(&replace);
            out.push('\n');
        }
        out.push_str(")\n");
    }
    out
}

// ---- TypeScript -----------------------------------------------------------

/// The runners a TypeScript test can be run with.
const TS_RUNNERS: &[&str] = &["vitest", "bun", "node"];

fn typescript(ask: &Ask<'_>, written: &mut Written) -> Result<serde_json::Value, String> {
    let packages = ts_package_dirs(ask);
    let vitest = packages
        .iter()
        .map(|dir| dir.join("node_modules/.bin/vitest"))
        .find(|bin| bin.exists());
    let bun_app = packages
        .iter()
        .any(|dir| dir.join("bun.lock").exists() || dir.join("bun.lockb").exists());
    let runner = match ask.runner {
        Some(runner) if TS_RUNNERS.contains(&runner) => runner,
        Some(other) => {
            return Err(format!(
                "unknown TypeScript runner {other:?}; expected one of: {}",
                TS_RUNNERS.join(", ")
            ));
        }
        None if vitest.is_some() => "vitest",
        None if bun_app => "bun",
        None => "node",
    };
    require_ts_sdk(ask.dir, ask.meta.services.iter().map(|svc| svc.lang))?;
    let file = file_name(ServiceLang::TypeScript);
    let cmd = match runner {
        "vitest" => {
            let Some(vitest) = vitest else {
                return Err(
                    "vitest runner was requested, but vitest is not installed in the app's node_modules"
                        .to_string(),
                );
            };
            put(
                &ask.dir.join("vitest.config.mjs"),
                &format!(
                    "// Written by Encore for a validation run.\n\
                     export default {{\n  \
                       test: {{\n    \
                         include: [{file:?}],\n    \
                         setupFiles: [\"@encore.dev/sdk/testing/vitest\"],\n    \
                         testTimeout: 120_000,\n    \
                         hookTimeout: 120_000,\n  \
                       }},\n\
                     }};\n"
                ),
            )?;
            vec![
                vitest.to_string_lossy().into_owned(),
                "run".to_string(),
                "--config".to_string(),
                "vitest.config.mjs".to_string(),
            ]
        }
        "bun" => {
            written.notes.push(
                "Bun's runner says nothing of how each test ended: tests not wrapped in \
                 `system.scoped` show no outcome; their run's exit code says"
                    .to_string(),
            );
            vec![
                "bun".to_string(),
                "test".to_string(),
                "--preload".to_string(),
                "@encore.dev/sdk/testing/bun".to_string(),
                format!("./{file}"),
            ]
        }
        _ => vec![
            "node".to_string(),
            "--test".to_string(),
            "--import".to_string(),
            "@encore.dev/sdk/testing/node".to_string(),
            file.to_string(),
        ],
    };
    written.notes.push(format!("TypeScript runner: {runner}"));
    Ok(custom(cmd))
}

/// Every runner preloads an SDK subpath from the overlay. A workspace can
/// hoist the package above the app. Yarn Plug'n'Play resolves it through its
/// own loader, in which case leave the check to the runner.
fn require_ts_sdk(dir: &Path, languages: impl Iterator<Item = ServiceLang>) -> Result<(), String> {
    if dir.ancestors().any(|parent| {
        parent
            .join("node_modules/@encore.dev/sdk/package.json")
            .is_file()
            || parent.join(".pnp.cjs").is_file()
    }) {
        return Ok(());
    }
    let mut alternatives: Vec<_> = languages
        .filter(|lang| *lang != ServiceLang::TypeScript)
        .map(|lang| lang.as_str())
        .collect();
    alternatives.sort_unstable();
    alternatives.dedup();
    let mut message = "A TypeScript validation needs @encore.dev/sdk installed at the app root or in its workspace so the test runner can import it. Install the SDK there".to_string();
    if !alternatives.is_empty() {
        message.push_str(&format!(
            ", or write the validation in a service language ({}) and set lang accordingly",
            alternatives.join(", ")
        ));
    }
    message.push('.');
    Err(message)
}

/// The app's TypeScript package directories, where its dependencies are
/// installed: its root, then each TypeScript service's, nearest the root
/// first.
fn ts_package_dirs(ask: &Ask<'_>) -> Vec<PathBuf> {
    let mut dirs = vec![ask.app_root.to_path_buf()];
    for svc in &ask.meta.services {
        if svc.lang == ServiceLang::TypeScript {
            for dir in Path::new(&svc.root_dir).ancestors() {
                if !dir.starts_with(ask.app_root) {
                    break;
                }
                if dir.join("package.json").exists() && !dirs.iter().any(|d| d == dir) {
                    dirs.push(dir.to_path_buf());
                }
            }
        }
    }
    dirs
}

// ---- Python -------------------------------------------------------------

fn python(ask: &Ask<'_>, written: &mut Written) -> Result<serde_json::Value, String> {
    let project = python_project(ask).ok_or_else(|| {
        "the app has no pyproject.toml, at its root or in a Python suite's or service's \
         directory, whose environment the test could run in"
            .to_string()
    })?;
    let runner = include_str!("../test/python_runner.py").to_string();
    let venv_python = project.join(".venv/bin/python");
    let mut cmd: Vec<String> = match crate::daemon::python::PythonTool::detect(&project) {
        crate::daemon::python::PythonTool::Uv => vec![
            "uv".to_string(),
            "run".to_string(),
            "--project".to_string(),
            project.to_string_lossy().into_owned(),
            "python".to_string(),
        ],
        _ if venv_python.exists() => vec![venv_python.to_string_lossy().into_owned()],
        _ => vec!["python3".to_string()],
    };
    cmd.extend(["-c".to_string(), runner]);
    // The project's pytest configuration, as its own tests run with it
    // (`asyncio_mode`, say): pytest looks for one above the test file,
    // which in the overlay finds none of the project's.
    let pyproject = project.join("pyproject.toml");
    let config = [project.join("pytest.ini"), pyproject.clone()]
        .into_iter()
        .find(|path| match path == &pyproject {
            true => std::fs::read_to_string(path).is_ok_and(|t| t.contains("[tool.pytest")),
            false => path.exists(),
        });
    if let Some(config) = config {
        cmd.extend([
            "-c".to_string(),
            config.to_string_lossy().into_owned(),
            "--rootdir".to_string(),
            ask.dir.to_string_lossy().into_owned(),
        ]);
    }
    cmd.extend([
        "-p".to_string(),
        "no:cacheprovider".to_string(),
        file_name(ServiceLang::Python).to_string(),
    ]);
    written.notes.push(format!(
        "Python environment: {}",
        project
            .strip_prefix(ask.app_root)
            .ok()
            .filter(|rel| !rel.as_os_str().is_empty())
            .map_or_else(
                || "the app root".to_string(),
                |rel| rel.display().to_string()
            )
    ));
    Ok(custom(cmd))
}

/// The Python project the test runs in: of the app root's, the app's own
/// Python suites' and its Python services' (the nearest to each), in that
/// order, the first that has pytest, else the first.
fn python_project(ask: &Ask<'_>) -> Option<PathBuf> {
    let nearest = |dir: &str| {
        Path::new(dir)
            .ancestors()
            .take_while(|d| d.starts_with(ask.app_root))
            .find(|d| d.join("pyproject.toml").exists())
            .map(Path::to_path_buf)
    };
    let mut projects: Vec<PathBuf> = Vec::new();
    let candidates = std::iter::once(ask.app_root.to_path_buf())
        .filter(|root| root.join("pyproject.toml").exists())
        .chain(
            ask.meta
                .suites
                .iter()
                .filter(|suite| suite.lang == ServiceLang::Python && !suite.hidden)
                .filter_map(|suite| nearest(&suite.root_dir)),
        )
        .chain(
            ask.meta
                .services
                .iter()
                .filter(|svc| svc.lang == ServiceLang::Python)
                .filter_map(|svc| nearest(&svc.root_dir)),
        );
    for dir in candidates {
        if !projects.contains(&dir) {
            projects.push(dir);
        }
    }
    let has_pytest = |dir: &PathBuf| {
        ["uv.lock", "poetry.lock", "pdm.lock", "pyproject.toml"]
            .iter()
            .filter_map(|file| std::fs::read_to_string(dir.join(file)).ok())
            .any(|text| text.contains("pytest"))
    };
    projects
        .iter()
        .find(|dir| has_pytest(dir))
        .or(projects.first())
        .cloned()
}

// ---- Rust ---------------------------------------------------------------

fn rust(ask: &Ask<'_>, written: &mut Written) -> Result<(), String> {
    use toml_edit::{DocumentMut, Item, Table};

    let crates: Vec<PathBuf> = ask
        .meta
        .services
        .iter()
        .filter(|svc| svc.lang == ServiceLang::Rust)
        .filter_map(|svc| {
            Path::new(&svc.root_dir)
                .ancestors()
                .take_while(|dir| dir.starts_with(ask.app_root))
                .find(|dir| dir.join("Cargo.toml").exists())
                .map(Path::to_path_buf)
        })
        .collect();
    if crates.is_empty() {
        return Err(
            "the app has no Rust service to inherit dependencies from for a Rust validation test"
                .to_string(),
        );
    }
    // The workspace the services are members of, if any: what their
    // `workspace = true` dependencies are, its lock and its target.
    let workspace_root = crates[0]
        .ancestors()
        .take_while(|dir| dir.starts_with(ask.app_root))
        .find(|dir| read_toml(&dir.join("Cargo.toml")).is_some_and(|t| t.contains_key("workspace")))
        .map(Path::to_path_buf);
    let workspace_toml = workspace_root
        .as_ref()
        .and_then(|root| read_toml(&root.join("Cargo.toml")));
    let workspace_deps = workspace_toml
        .as_ref()
        .and_then(|toml| toml.get("workspace")?.get("dependencies")?.as_table_like());

    let mut deps: BTreeMap<String, Item> = BTreeMap::new();
    for dir in &crates {
        let Some(manifest) = read_toml(&dir.join("Cargo.toml")) else {
            continue;
        };
        for table in ["dependencies", "dev-dependencies"] {
            let Some(listed) = manifest.get(table).and_then(|t| t.as_table_like()) else {
                continue;
            };
            for (name, spec) in listed.iter() {
                let inherited = spec
                    .as_table_like()
                    .and_then(|t| t.get("workspace"))
                    .and_then(|w| w.as_bool())
                    == Some(true);
                let resolved = match inherited {
                    true => {
                        let (Some(root), Some(base)) =
                            (&workspace_root, workspace_deps.and_then(|d| d.get(name)))
                        else {
                            continue;
                        };
                        let mut base = absolute_path(as_table(base), root);
                        // The member's features are added to the workspace's.
                        let features = spec
                            .as_table_like()
                            .and_then(|t| t.get("features"))
                            .and_then(|f| f.as_array());
                        if let Some(features) = features {
                            let mut all = base
                                .get("features")
                                .and_then(|f| f.as_array())
                                .cloned()
                                .unwrap_or_default();
                            for feature in features.iter() {
                                all.push(feature.clone());
                            }
                            base.insert("features", toml_edit::value(all));
                        }
                        base
                    }
                    false => absolute_path(as_table(spec), dir),
                };
                // The app's own crates: a service is no library to test
                // against, and the test reaches it over the network.
                if let Some(path) = resolved.get("path").and_then(|p| p.as_str())
                    && Path::new(path).starts_with(ask.app_root)
                {
                    continue;
                }
                match deps.get_mut(name) {
                    // Listed by another crate too: with the features of both.
                    Some(Item::Table(known)) => add_features(known, &resolved),
                    _ => {
                        deps.insert(name.to_string(), Item::Table(resolved));
                    }
                }
            }
        }
    }

    // A test that drives a browser with chromiumoxide needs the SDK's
    // feature for it.
    if ask.code.contains("chromiumoxide") {
        let sdk = deps.iter_mut().find(|(name, spec)| {
            name.as_str() == SDK_CRATE
                || spec.get("package").and_then(|p| p.as_str()) == Some(SDK_CRATE)
        });
        if let Some((_, Item::Table(spec))) = sdk {
            let mut features = spec
                .get("features")
                .and_then(|f| f.as_array())
                .cloned()
                .unwrap_or_default();
            if !features.iter().any(|f| f.as_str() == Some("chromiumoxide")) {
                features.push("chromiumoxide");
            }
            spec.insert("features", toml_edit::value(features));
        }
    }

    let mut doc = DocumentMut::new();
    let mut package = Table::new();
    package.insert("name", toml_edit::value("validation"));
    package.insert("version", toml_edit::value("0.0.0"));
    package.insert("edition", toml_edit::value("2021"));
    package.insert("publish", toml_edit::value(false));
    doc.insert("package", Item::Table(package));
    // A workspace of its own: the overlay is in no workspace of the app's.
    doc.insert("workspace", Item::Table(Table::new()));
    let mut dependencies = Table::new();
    for (name, spec) in deps {
        dependencies.insert(&name, spec);
    }
    doc.insert("dependencies", Item::Table(dependencies));
    put(
        &ask.dir.join("Cargo.toml"),
        &format!("# Written by Encore for a validation run.\n{doc}"),
    )?;

    // Built as the app is: with its lock, in its target directory, so that
    // what the app has built already is not built again.
    let lock_dir = workspace_root.clone().unwrap_or_else(|| crates[0].clone());
    if let Ok(lock) = std::fs::read_to_string(lock_dir.join("Cargo.lock")) {
        put(&ask.dir.join("Cargo.lock"), &lock)?;
    }
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| lock_dir.join("target"));
    written.env.push((
        "CARGO_TARGET_DIR".to_string(),
        target.to_string_lossy().into_owned(),
    ));
    Ok(())
}

/// Adds the features `other` turns on to those of `spec`.
fn add_features(spec: &mut toml_edit::Table, other: &toml_edit::Table) {
    let Some(more) = other.get("features").and_then(|f| f.as_array()) else {
        return;
    };
    let mut features = spec
        .get("features")
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();
    for feature in more.iter() {
        if !features.iter().any(|f| f.as_str() == feature.as_str()) {
            features.push(feature.clone());
        }
    }
    spec.insert("features", toml_edit::value(features));
}

/// The Rust SDK's crate.
const SDK_CRATE: &str = "encore-dev";

fn read_toml(path: &Path) -> Option<toml_edit::DocumentMut> {
    std::fs::read_to_string(path).ok()?.parse().ok()
}

/// A dependency's spec as a table: `"1"` is `{ version = "1" }`.
fn as_table(spec: &toml_edit::Item) -> toml_edit::Table {
    if let Some(version) = spec.as_str() {
        let mut table = toml_edit::Table::new();
        table.insert("version", toml_edit::value(version));
        return table;
    }
    let mut table = toml_edit::Table::new();
    if let Some(listed) = spec.as_table_like() {
        for (key, value) in listed.iter() {
            table.insert(key, value.clone());
        }
    }
    table
}

/// A dependency's spec with its `path` made absolute against `dir`, the
/// directory of the manifest it is from.
fn absolute_path(mut spec: toml_edit::Table, dir: &Path) -> toml_edit::Table {
    if let Some(path) = spec.get("path").and_then(|p| p.as_str()) {
        let absolute = dir.join(path);
        let absolute = encore_lib::paths::canonicalize(&absolute).unwrap_or(absolute);
        spec.insert(
            "path",
            toml_edit::value(absolute.to_string_lossy().into_owned()),
        );
    }
    spec
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typescript_validation_checks_dependencies_from_the_overlay() {
        let workspace = tempfile::tempdir().unwrap();
        let app = workspace.path().join("app");
        let overlay = app.join(".encore/validations/check");
        let sdk = Path::new("node_modules/@encore.dev/sdk");
        let service = app.join("frontend").join(sdk);
        std::fs::create_dir_all(&service).unwrap();
        std::fs::write(service.join("package.json"), "{}").unwrap();
        let check = || require_ts_sdk(&overlay, [ServiceLang::Rust].into_iter());
        let error = check().unwrap_err();
        assert!(error.contains("@encore.dev/sdk") && error.contains("rust"));
        let hoisted = workspace.path().join(sdk);
        std::fs::create_dir_all(&hoisted).unwrap();
        std::fs::write(hoisted.join("package.json"), "{}").unwrap();
        check().unwrap();
    }

    // `/`-separated absolute paths, as Unix spells them.
    #[cfg(unix)]
    #[test]
    fn a_go_suite_requires_and_replaces_what_the_app_does() {
        let app = "module example.com/shop\n\ngo 1.25\n\ntoolchain go1.25.3\n\n\
                   require (\n\tsdk.encore.dev/v2 v2.1.0\n\tgithub.com/x/y v1.2.3 // indirect\n)\n\n\
                   require github.com/z/w v0.0.1\n\n\
                   replace sdk.encore.dev/v2 => ../sdk\n\n\
                   replace (\n\tgithub.com/x/y => ./y\n)\n";
        let app_path = Path::new("/src/shop/go.mod");
        let got = go_mod(app_path, app, None);
        let lit = |p: &str| format!("\"{}\"", Path::new(p).display());
        assert_eq!(
            got,
            format!(
                "module validation\n\ngo 1.25\ntoolchain go1.25.3\n\nrequire (\n\
                 \tsdk.encore.dev/v2 v2.1.0\n\tgithub.com/x/y v1.2.3 // indirect\n\
                 \tgithub.com/z/w v0.0.1\n)\n\nreplace (\n\
                 \tsdk.encore.dev/v2 => {}\n\tgithub.com/x/y => {}\n)\n",
                lit("/src/sdk"),
                lit("/src/shop/y"),
            )
        );
    }

    /// A suite of an app with a `go.work` resolves what the workspace does: its
    /// modules from their directories, published or not, and what it replaces,
    /// the `go.work`'s replacements before its modules'.
    #[cfg(unix)]
    #[test]
    fn a_go_suite_of_a_workspace_replaces_what_the_workspace_does() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let file = |name: &str, contents: &str| {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            path
        };
        let app = "module example.com/shop\n\ngo 1.25\n\n\
                   require example.com/lib v0.0.0\n\n\
                   replace example.com/lib => ../stale\n\
                   replace example.com/x => ./x-of-shop\n\
                   replace example.com/y => ./y\n";
        let app_path = file("shop/go.mod", app);
        file("lib/go.mod", "module example.com/lib // here\n\ngo 1.25\n");
        let work = file(
            "go.work",
            "go 1.25\n\nuse (\n\t./shop\n\t./lib\n\t./missing\n)\n\n\
             replace example.com/x => ./x-of-work\n",
        );
        let work = GoWork::read(&work).unwrap();
        let lit = |p: &str| format!("\"{}\"", root.join(p).display());
        assert_eq!(
            go_mod(&app_path, app, Some(&work)),
            format!(
                "module validation\n\ngo 1.25\n\nrequire (\n\texample.com/lib v0.0.0\n)\n\n\
                 replace (\n\texample.com/shop => {}\n\texample.com/lib => {}\n\
                 \texample.com/x => {}\n\texample.com/y => {}\n)\n",
                lit("shop"),
                lit("lib"),
                lit("x-of-work"),
                lit("shop/y"),
            )
        );
    }

    #[test]
    fn a_dependency_two_crates_list_has_the_features_of_both() {
        let doc: toml_edit::DocumentMut =
            "a = { version = \"1\", features = [\"x\"] }\nb = { version = \"1\", features = [\"x\", \"y\"] }\n"
                .parse()
                .unwrap();
        let mut a = as_table(&doc["a"]);
        add_features(&mut a, &as_table(&doc["b"]));
        let features: Vec<&str> = a["features"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|f| f.as_str())
            .collect();
        assert_eq!(features, ["x", "y"]);
    }

    #[test]
    fn a_dependency_is_a_table_with_its_path_made_absolute() {
        let doc: toml_edit::DocumentMut =
            "a = \"1\"\nb = { path = \"../sdk\", features = [\"x\"] }\n"
                .parse()
                .unwrap();
        assert_eq!(as_table(&doc["a"])["version"].as_str(), Some("1"));
        let dir = Path::new("/nowhere/app/orders");
        let got = absolute_path(as_table(&doc["b"]), dir);
        assert_eq!(
            got["path"].as_str(),
            Some(dir.join("../sdk").to_str().unwrap())
        );
        assert_eq!(
            got["features"]
                .as_array()
                .and_then(|a| a.get(0))
                .and_then(|v| v.as_str()),
            Some("x")
        );
    }
}
