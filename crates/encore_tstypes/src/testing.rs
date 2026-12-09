//! Test scaffolding: an in-memory workspace with a path-suffix resolver (so
//! resolution tests need no filesystem and no `node_modules`), plus the
//! event-logging database the incremental tests assert against.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::input::{
    FileLoader, Loader, ModuleResolver, Resolver, SourceFile, Toolchain, TsWorkspace,
};

/// A database that records salsa events, for incremental assertions.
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

/// The names of the queries that executed (`WillExecute`) in `events`, in
/// order.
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

/// An in-memory module resolver over a fixed file set.
///
/// Approximates Node resolution well enough for tests:
/// - relative specifiers resolve against the importer's directory, trying
///   the exact path, `.ts`, `.d.ts`, and `/index.ts`;
/// - bare specifiers resolve under `<root>/node_modules/<specifier>`, with
///   the same suffixes plus `package.json`-free `index.d.ts`.
#[derive(Debug, Default)]
pub struct MapResolver {
    /// Every resolvable path (app files and dependency files).
    pub paths: Vec<Arc<str>>,
    /// The workspace root that `node_modules` hangs off.
    pub root: Arc<str>,
}

impl MapResolver {
    fn lookup(&self, candidate: &str) -> Option<Arc<str>> {
        let suffixes = ["", ".ts", ".d.ts", "/index.ts", "/index.d.ts", "/mod.ts"];
        for suffix in suffixes {
            let attempt = format!("{candidate}{suffix}");
            if let Some(found) = self.paths.iter().find(|p| ***p == *attempt) {
                return Some(found.clone());
            }
        }
        None
    }
}

impl ModuleResolver for MapResolver {
    fn resolve(&self, importer_dir: &str, specifier: &str) -> Option<Arc<str>> {
        if let Some(rel) = specifier.strip_prefix("./") {
            return self.lookup(&format!("{importer_dir}/{rel}"));
        }
        if specifier.starts_with("../") {
            // Normalize one level of `../` at a time.
            let mut dir = importer_dir;
            let mut rest = specifier;
            while let Some(up) = rest.strip_prefix("../") {
                dir = &dir[..dir.rfind('/').unwrap_or(0)];
                rest = up;
            }
            return self.lookup(&format!("{dir}/{rest}"));
        }
        // Bare specifier: node_modules under the root.
        self.lookup(&format!("{}/node_modules/{specifier}", self.root))
    }
}

/// An in-memory dependency file loader.
#[derive(Debug, Default)]
pub struct MapLoader {
    pub files: BTreeMap<Arc<str>, Arc<str>>,
}

impl FileLoader for MapLoader {
    fn read(&self, path: &str) -> Option<Arc<str>> {
        self.files.get(path).cloned()
    }
}

/// Builds a workspace rooted at `/app` from `(path, text)` pairs. Paths
/// starting with `node_modules/` become dependency files (readable through
/// the loader, resolvable as bare specifiers); everything else becomes an
/// app [`SourceFile`].
pub fn workspace(db: &dyn salsa::Database, files: &[(&str, &str)]) -> TsWorkspace {
    let root: Arc<str> = "/app".into();

    let mut app_files = Vec::new();
    let mut dep_files = BTreeMap::new();
    let mut paths = Vec::new();

    for (index, (path, text)) in files.iter().enumerate() {
        let full: Arc<str> = format!("/app/{path}").into();
        paths.push(full.clone());
        if path.starts_with("node_modules/") {
            dep_files.insert(full, Arc::<str>::from(*text));
        } else {
            app_files.push(SourceFile::new(db, full, Arc::from(*text), index as u32));
        }
    }
    app_files.sort_by(|a, b| a.path(db).cmp(b.path(db)));

    let toolchain = Toolchain::new(
        db,
        Resolver(Arc::new(MapResolver {
            paths,
            root: root.clone(),
        })),
        Loader(Arc::new(MapLoader { files: dep_files })),
        0,
    );

    TsWorkspace::new(db, toolchain, app_files, vec![root])
}

/// The app module for a path given to [`workspace`].
pub fn module<'db>(
    db: &'db dyn salsa::Database,
    ws: TsWorkspace,
    path: &str,
) -> crate::TsModule<'db> {
    crate::names::app_module(db, ws, Arc::from(format!("/app/{path}")))
        .unwrap_or_else(|| panic!("no app module at {path}"))
}
