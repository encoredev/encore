//! Which files a service is compiled from: the transitive import closure of
//! ADR 0005, so a live reload restarts exactly the services an edit affects.
//!
//! ```text
//!   direct_deps(ws, file)  ──►  service_closure(ws, config)  ──►  watch::service_fingerprints
//!   per language, by value      worklist over direct_deps
//!   (backdates when a file's    (backdates when the file set
//!   imports are unchanged)       it reaches is unchanged)
//! ```
//!
//! The closure is walked with a worklist inside one query rather than by
//! queries recursing into each other: import cycles are legal in TypeScript and
//! Python, and a recursive query would need salsa's cycle machinery to express
//! what a `seen` set already does.
//!
//! A language whose import graph is not tracked yet answers `None`, and so
//! does the closure of any service that reaches one of its files. The caller
//! then falls back to the conservative rule — every file outside a service
//! counts for every service — so an untracked edge restarts too much rather
//! than too little.

use std::collections::HashSet;

use crate::db::Db;
use crate::ir::ServiceLang;
use crate::queries::{FileRole, SourceFile, Workspace, app_services, service, service_roots};

/// The workspace files `file` directly depends on, not counting itself: what
/// must be rebuilt when they change. `Some(&[])` for a file that depends on
/// nothing (a `go.mod`, a config file); `None` when the file's language has no
/// tracked import graph yet.
pub fn direct_deps(db: &dyn Db, ws: Workspace, file: SourceFile) -> Option<&[SourceFile]> {
    match file.role(db) {
        FileRole::Go => crate::go::deps::go_direct_deps(db, ws, file).as_deref(),
        FileRole::TypeScript => crate::ts::deps::ts_direct_deps(db, ws, file).as_deref(),
        FileRole::Python => crate::py::deps::py_direct_deps(db, ws, file).as_deref(),
        FileRole::Rust => crate::rs::deps::rs_direct_deps(db, ws, file).as_deref(),
        FileRole::PackageJson
        | FileRole::TsConfig
        | FileRole::PyProject
        | FileRole::CargoToml
        | FileRole::EncoreService
        | FileRole::EncoreFrontend
        | FileRole::EncoreGateway
        | FileRole::EncoreDomain
        | FileRole::EncoreSystest
        | FileRole::AppManifest
        | FileRole::GoMod
        | FileRole::OpenApiSpec
        | FileRole::GraphQlSchema
        | FileRole::GraphQlQuery
        | FileRole::Proto
        | FileRole::DotEnv => Some(&[]),
    }
}

/// Every workspace file compiled into the service that `config` (its
/// `encore.service.json`) declares: the service's own sources in its language,
/// plus everything they transitively depend on, wherever it lives — another
/// service's directory included. Sorted by `file_id`.
///
/// `None` when `config` declares no service, when the service has no root to
/// own sources in, or when the walk reached a file whose dependencies are not
/// tracked (see the module docs).
#[salsa::tracked(returns(ref))]
pub fn service_closure(db: &dyn Db, ws: Workspace, config: SourceFile) -> Option<Vec<SourceFile>> {
    let svc = service(db, config)?;
    if svc.root_dir.is_empty() {
        return None;
    }
    let role = source_role(svc.lang);
    let roots = service_roots(db, ws);

    let mut seen: HashSet<SourceFile> = HashSet::new();
    let mut queue: Vec<SourceFile> = ws
        .files(db)
        .iter()
        .copied()
        .filter(|f| f.role(db) == role && roots.owner(f.path(db)) == Some(svc.name.as_str()))
        .collect();
    seen.extend(queue.iter().copied());

    while let Some(file) = queue.pop() {
        for &dep in direct_deps(db, ws, file)? {
            if seen.insert(dep) {
                queue.push(dep);
            }
        }
    }

    let mut files: Vec<SourceFile> = seen.into_iter().collect();
    files.sort_by_key(|f| f.file_id(db));
    Some(files)
}

/// The root directory of the service whose directory holds `file`.
pub fn source_root_of(db: &dyn Db, ws: Workspace, file: SourceFile) -> Option<String> {
    let services = app_services(db, ws);
    let roots = service_roots(db, ws);
    let name = roots.owner(file.path(db))?;
    services
        .iter()
        .find(|s| s.name == name)
        .map(|s| s.root_dir.clone())
}

/// The file role a service's own sources have.
fn source_role(lang: ServiceLang) -> FileRole {
    match lang {
        ServiceLang::TypeScript => FileRole::TypeScript,
        ServiceLang::Go => FileRole::Go,
        ServiceLang::Rust => FileRole::Rust,
        ServiceLang::Python => FileRole::Python,
    }
}
