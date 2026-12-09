//! Test helpers: a database with an event log, an in-memory file loader, a
//! workspace builder, and assertions over salsa's recorded events.
//!
//! The event-log assertions are the same primitives `encore_parser` uses
//! (modeled on rust-analyzer's `log_executed` and ruff/ty's
//! `assert_function_query_was_run`); they are generic over
//! `salsa::Database`, and `encore_parser`'s copies will be re-pointed here
//! once it depends on this crate.
//!
//! This module is `pub` (not `#[cfg(test)]`) because integration tests
//! compile against the crate as an external dependency, where `#[cfg(test)]`
//! items are invisible.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use salsa::plumbing::AsId;

use crate::input::{
    AppModule, BuildContext, DepModule, FileLoader, GoWorkspace, Loader, ModuleGraph, PkgFacts,
    SourceFile, Toolchain,
};

/// A salsa database recording every event, for incremental-behavior tests.
#[salsa::db]
#[derive(Clone)]
pub struct TestDatabase {
    storage: salsa::Storage<Self>,
    events: Arc<Mutex<Vec<salsa::Event>>>,
}

impl Default for TestDatabase {
    fn default() -> Self {
        let events: Arc<Mutex<Vec<salsa::Event>>> = Arc::default();
        let events_for_cb = events.clone();
        let storage = salsa::Storage::new(Some(Box::new(move |event| {
            if let Ok(mut log) = events_for_cb.lock() {
                log.push(event);
            }
        })));
        Self { storage, events }
    }
}

impl TestDatabase {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take and clear the recorded salsa events.
    pub fn take_events(&self) -> Vec<salsa::Event> {
        std::mem::take(&mut self.events.lock().expect("event log poisoned"))
    }
}

#[salsa::db]
impl salsa::Database for TestDatabase {}

/// An in-memory [`FileLoader`]: path → contents.
#[derive(Default)]
pub struct MemoryLoader {
    files: BTreeMap<String, Arc<str>>,
}

impl MemoryLoader {
    pub fn new(files: impl IntoIterator<Item = (impl Into<String>, impl Into<Arc<str>>)>) -> Self {
        MemoryLoader {
            files: files
                .into_iter()
                .map(|(path, text)| (path.into(), text.into()))
                .collect(),
        }
    }
}

impl FileLoader for MemoryLoader {
    fn read(&self, path: &str) -> Option<Arc<str>> {
        self.files.get(path).cloned()
    }

    fn list(&self, dir: &str) -> Option<Vec<Arc<str>>> {
        let prefix = format!("{dir}/");
        let names: Vec<Arc<str>> = self
            .files
            .keys()
            .filter_map(|path| path.strip_prefix(&prefix))
            .filter(|rest| !rest.contains('/'))
            .map(Arc::from)
            .collect();
        (!names.is_empty()).then_some(names)
    }
}

/// Builds a [`GoWorkspace`] over in-memory files: module `example.com` rooted
/// at `/app`, target `linux/amd64` so build-tag tests are host-independent.
pub struct TestWorkspace {
    files: Vec<(String, String)>,
    modules: Vec<(String, String)>,
    dep_files: Vec<(String, Arc<str>)>,
    dep_packages: BTreeMap<Arc<str>, PkgFacts>,
    /// The build list's modules (see [`TestWorkspace::dep_module`]).
    dep_modules: Vec<DepModule>,
    goroot: Option<Arc<str>>,
    parse_tests: bool,
}

impl Default for TestWorkspace {
    fn default() -> Self {
        TestWorkspace {
            files: Vec::new(),
            modules: vec![("example.com".to_string(), "/app".to_string())],
            dep_files: Vec::new(),
            dep_packages: BTreeMap::new(),
            dep_modules: Vec::new(),
            goroot: None,
            parse_tests: false,
        }
    }
}

impl TestWorkspace {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an app file at `path` (workspace-relative under `/app`).
    pub fn file(mut self, path: &str, text: &str) -> Self {
        self.files.push((format!("/app/{path}"), text.to_string()));
        self
    }

    /// Replaces the module table: (module path, root dir) pairs.
    pub fn modules(mut self, modules: &[(&str, &str)]) -> Self {
        self.modules = modules
            .iter()
            .map(|(path, dir)| (path.to_string(), dir.to_string()))
            .collect();
        self
    }

    pub fn parse_tests(mut self, on: bool) -> Self {
        self.parse_tests = on;
        self
    }

    /// Adds a dependency package: its `go list` facts plus its files, served
    /// through the in-memory loader (rooted at `/dep/<last path segment>`).
    pub fn dep(mut self, import_path: &str, name: &str, files: &[(&str, &str)]) -> Self {
        let dir = format!(
            "/dep/{}",
            import_path.rsplit('/').next().unwrap_or(import_path)
        );
        for (file_name, text) in files {
            self.dep_files
                .push((format!("{dir}/{file_name}"), Arc::from(*text)));
        }
        self.dep_packages.insert(
            Arc::from(import_path),
            PkgFacts {
                name: Arc::from(name),
                dir: Arc::from(dir.as_str()),
                go_files: files.iter().map(|(n, _)| Arc::from(*n)).collect(),
                test_go_files: Vec::new(),
                x_test_go_files: Vec::new(),
            },
        );
        self
    }

    /// Adds a module of the build list at `dir`, with its files (paths under
    /// `dir`), for its packages to be found through the module graph.
    pub fn dep_module(mut self, module_path: &str, dir: &str, files: &[(&str, &str)]) -> Self {
        for (rel, text) in files {
            self.dep_files
                .push((format!("{dir}/{rel}"), Arc::from(*text)));
        }
        self.dep_modules.push(DepModule {
            path: Arc::from(module_path),
            dir: Arc::from(dir),
        });
        self
    }

    /// Sets `GOROOT` to `dir`, with its files (paths under `dir`).
    pub fn goroot(mut self, dir: &str, files: &[(&str, &str)]) -> Self {
        for (rel, text) in files {
            self.dep_files
                .push((format!("{dir}/{rel}"), Arc::from(*text)));
        }
        self.goroot = Some(Arc::from(dir));
        self
    }

    /// Builds the inputs into `db`, returning the workspace and its files by
    /// path (for edits).
    pub fn build(self, db: &TestDatabase) -> (GoWorkspace, BTreeMap<String, SourceFile>) {
        let toolchain = Toolchain::new(
            db,
            Arc::new(self.dep_packages),
            Arc::new(ModuleGraph::new(self.dep_modules, self.goroot)),
            Loader(Arc::new(MemoryLoader::new(self.dep_files))),
            BuildContext {
                goos: "linux".into(),
                goarch: "amd64".into(),
                tags: Vec::new(),
                release_tags: Vec::new(),
            },
            0,
        );

        let mut by_path = BTreeMap::new();
        let mut files = Vec::new();
        for (index, (path, text)) in self.files.into_iter().enumerate() {
            let sf = SourceFile::new(db, Arc::from(path.as_str()), Arc::from(text), index as u32);
            by_path.insert(path, sf);
            files.push(sf);
        }
        files.sort_by(|a, b| a.path(db).cmp(b.path(db)));

        let modules = self
            .modules
            .into_iter()
            .map(|(path, dir)| AppModule {
                path: Arc::from(path),
                dir: Arc::from(dir),
            })
            .collect();

        let ws = GoWorkspace::new(db, toolchain, files, modules, self.parse_tests);
        (ws, by_path)
    }
}

// ---------------------------------------------------------------------------
// Event-log assertions
// ---------------------------------------------------------------------------

/// The names of the queries that executed (`WillExecute`) in `events`, in
/// order. Names come from salsa's `ingredient_debug_name`, e.g. `"parse"`.
pub fn executed_queries(db: &dyn salsa::Database, events: &[salsa::Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            salsa::EventKind::WillExecute { database_key } => Some(
                db.ingredient_debug_name(database_key.ingredient_index())
                    .into_owned(),
            ),
            _ => None,
        })
        .collect()
}

/// The query function's name: the last `::`-segment of its type name.
fn query_name<Q>(_query: &Q) -> &'static str {
    let full = std::any::type_name::<Q>();
    full.rsplit_once("::").map(|(_, name)| name).unwrap_or(full)
}

fn query_ran<Db, I>(db: &Db, query_name: &'static str, input: &I, events: &[salsa::Event]) -> bool
where
    Db: salsa::Database,
    I: AsId,
{
    let id = input.as_id();
    events.iter().any(|event| match &event.kind {
        salsa::EventKind::WillExecute { database_key } => {
            db.ingredient_debug_name(database_key.ingredient_index())
                .as_ref()
                == query_name
                && database_key.key_index() == id
        }
        _ => false,
    })
}

/// Assert that `query(.., input)` executed at least once within `events`.
/// The query's identity comes from the function value and the input's from
/// its salsa id, so a rename cannot silently desync an assertion.
pub fn assert_query_ran<Db, Q, QDb, I, R>(db: &Db, query: Q, input: I, events: &[salsa::Event])
where
    Db: salsa::Database,
    Q: Fn(QDb, I) -> R,
    I: AsId,
{
    let name = query_name(&query);
    let id = input.as_id();
    assert!(
        query_ran(db, name, &input, events),
        "expected query `{name}({id:?})` to have run, but it did not:\n{events:#?}"
    );
}

/// Assert that `query(.., input)` did *not* execute within `events`.
pub fn assert_query_not_run<Db, Q, QDb, I, R>(db: &Db, query: Q, input: I, events: &[salsa::Event])
where
    Db: salsa::Database,
    Q: Fn(QDb, I) -> R,
    I: AsId,
{
    let name = query_name(&query);
    let id = input.as_id();
    assert!(
        !query_ran(db, name, &input, events),
        "expected query `{name}({id:?})` not to have run, but it did:\n{events:#?}"
    );
}
