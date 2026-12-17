//! The Go edges of the service import closure (see [`crate::deps`]).
//!
//! Go compiles a package as a unit, so the edges are package-granular: a file
//! depends on every file of its own package, on every file of each app
//! package that package imports, and on its module's `go.mod` (which pins the
//! versions of everything outside the app).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::Db;
use crate::go::queries::go_file_context;
use crate::queries::{FileRole, SourceFile, Workspace, files_by_id};

/// The workspace files a Go file directly depends on (see
/// [`crate::deps::direct_deps`]), sorted by `file_id`. `None` for a file
/// outside any known module: without a module there are no import paths, so
/// its edges cannot be known.
///
/// Reads the package's file list and its import edges, both derived from file
/// headers alone, so a body edit never re-runs it.
#[salsa::tracked(returns(ref))]
pub fn go_direct_deps(db: &dyn Db, ws: Workspace, file: SourceFile) -> Option<Vec<SourceFile>> {
    let gws = ws.go(db)?;
    let (pkg, _) = go_file_context(db, ws).context_of(file.file_id(db))?;

    let mut ids: BTreeSet<u32> = BTreeSet::new();
    let mut add_package = |p: encore_gotypes::Package<'_>| {
        for &gf in p.files(db) {
            if let encore_gotypes::FileOrigin::App(sf) = gf.origin(db) {
                ids.insert(sf.file_id(db));
            }
        }
    };
    add_package(pkg);
    for &dep in encore_gotypes::package_imports(db, gws, pkg) {
        add_package(dep);
    }
    ids.remove(&file.file_id(db));

    let by_id = files_by_id(db, ws);
    let mut deps: Vec<SourceFile> = ids.iter().filter_map(|id| by_id.get(id).copied()).collect();

    // The module's `go.mod`: modules are sorted longest root first, so the
    // first whose path prefixes the package's is the one that owns it.
    let import_path = pkg.import_path(db);
    let module = gws.modules(db).iter().find(|m| {
        **import_path == *m.path
            || import_path
                .strip_prefix(&*m.path)
                .is_some_and(|rest| rest.starts_with('/'))
    });
    if let Some(module) = module
        && let Some(&go_mod) = go_mods_by_dir(db, ws).get(&*module.dir)
    {
        deps.push(go_mod);
    }
    Some(deps)
}

/// The workspace's `go.mod`s, keyed by their module's directory as the Go
/// semantic layer names it (see [`crate::go_workspace::module_dir`]).
/// Depends only on the file set and paths, as [`crate::queries::file_index`]
/// does.
#[salsa::tracked(returns(ref))]
fn go_mods_by_dir(db: &dyn Db, ws: Workspace) -> BTreeMap<String, SourceFile> {
    ws.files(db)
        .iter()
        .filter(|f| f.role(db) == FileRole::GoMod)
        .map(|f| (crate::go_workspace::module_dir(f.path(db)), *f))
        .collect()
}

/// The patterns of a Go file's `//go:embed` directives. A line scan, re-run on
/// every edit to the file; it backdates when the directives are unchanged.
#[salsa::tracked(returns(ref))]
pub fn go_file_embeds(db: &dyn Db, file: SourceFile) -> Vec<String> {
    crate::go::embed::directive_patterns(file.text(db))
}

/// One `//go:embed` directive's worth of patterns, and the Go file declaring
/// them — relative to whose directory they resolve.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct EmbedDirective {
    pub embedder: String,
    pub patterns: Vec<String>,
}

impl EmbedDirective {
    pub(crate) fn dir(&self) -> &Path {
        Path::new(&self.embedder).parent().unwrap_or(Path::new(""))
    }

    pub(crate) fn may_match(&self, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(self.dir()) else {
            return false;
        };
        self.patterns
            .iter()
            .any(|pattern| crate::go::embed::may_match(pattern, relative))
    }
}

/// Every Go file's `//go:embed` patterns, in file order.
#[salsa::tracked(returns(ref))]
pub fn go_embeds(db: &dyn Db, ws: Workspace) -> Vec<EmbedDirective> {
    ws.files(db)
        .iter()
        .filter(|f| f.role(db) == crate::queries::FileRole::Go)
        .filter_map(|&f| {
            let patterns = go_file_embeds(db, f);
            (!patterns.is_empty()).then(|| EmbedDirective {
                embedder: f.path(db).clone(),
                patterns: patterns.clone(),
            })
        })
        .collect()
}
