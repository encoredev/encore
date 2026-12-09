//! Environment variable reads (ADR 0011): where the app's code reads an
//! environment variable by name, and whose code that is.
//!
//! ```text
//!   walk_result(ws, file).env_reads   per language: each read whose name
//!        │                            the code writes out (span-free)
//!        ▼
//!   env_var_records(ws)               owned and positioned, for the metadata
//! ```
//!
//! A read belongs to the service or file-declared frontend whose root holds
//! its file, the deepest one when roots nest; a read in no such root is
//! unowned (shared library code, which any service may run). Unlike a
//! resource usage (ADR 0004) a read grants nothing, so nothing here is ever
//! an error: a read Encore cannot name is simply not recorded.

use crate::db::Db;
use crate::ir::{EnvVarOwner, EnvVarRecord};
use crate::queries::{Workspace, app_services, frontend, positions};
use crate::usage::{location, walk_result};

/// Every environment variable read in the app's code, owned and positioned,
/// in workspace and then source order.
#[salsa::tracked(returns(ref))]
pub fn env_var_records(db: &dyn Db, ws: Workspace) -> Vec<EnvVarRecord> {
    let services = app_services(db, ws);
    let frontends: Vec<_> = ws
        .files(db)
        .iter()
        .filter_map(|&file| frontend(db, file))
        .collect();
    let mut out = Vec::new();
    for &file in ws.files(db) {
        let reads = &walk_result(db, ws, file).env_reads;
        if reads.is_empty() {
            continue;
        }
        let path = std::path::Path::new(file.path(db));
        let roots = services
            .iter()
            .map(|s| (s.root_dir.as_str(), EnvVarOwner::Service(s.name.clone())))
            .chain(
                frontends
                    .iter()
                    .map(|f| (f.root_dir.as_str(), EnvVarOwner::Frontend(f.name.clone()))),
            );
        let owner = roots
            .filter(|(root, _)| !root.is_empty() && path.starts_with(root))
            .max_by_key(|(root, _)| root.len())
            .map(|(_, owner)| owner)
            .unwrap_or(EnvVarOwner::Unowned);
        let positions = positions(db, file);
        for read in reads {
            let Some(entry) = positions.get(read.node_id.0 as usize) else {
                continue;
            };
            out.push(EnvVarRecord {
                owner: owner.clone(),
                name: read.name.clone(),
                at_build: read.at_build,
                location: location(db, file, entry.range),
            });
        }
    }
    out
}
