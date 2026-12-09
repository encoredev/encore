//! The package-aware Go discovery path.
//!
//! Constructor matching used to be textual: `postgres.NewDatabase` matched
//! whenever a file imported *anything* under the alias `postgres`. This path
//! resolves names through the Go semantic layer instead, so:
//!
//! - a package-level `var postgres = …` shadowing the import stops the match in
//!   every file of the package;
//! - a body-local `postgres := …` stops it at exactly the occurrences it
//!   shadows;
//! - an un-aliased import whose package clause differs from its path's last
//!   segment matches under its *real* name.
//!
//! The walk reads the always-fresh parse (its positions must agree with the
//! occurrence classification, which is position-keyed), emits span-free
//! summaries, and **backdates by value** — a body edit re-runs the walk (one
//! file, cheap) but everything downstream of an unchanged summary stays put.
//!
//! A file outside any known module — a lone fixture with no `go.mod` — falls
//! back to the syntactic resolver, which is the old behavior.

use std::collections::{BTreeMap, HashMap, HashSet};

use encore_gotypes::{IdentKind, body_names, file_imports, package_scope};

use crate::Db;
use crate::go::parseutil::GoNameResolver;
use crate::queries::{ParsedModule, SourceFile, StructuralResult, Workspace, parse};

/// The semantic-layer context of each workspace Go file: which package it
/// belongs to, and its mirrored handle. Keyed by `file_id` (the mirror
/// preserves it). A file outside any known module has no entry.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GoFileIndex<'db> {
    by_id: BTreeMap<u32, (encore_gotypes::Package<'db>, encore_gotypes::GoFile<'db>)>,
}

// SAFETY: Standard hand-written `Update`: overwrite `*old` and report change
// via `PartialEq`. Contents are salsa handles comparing by id.
unsafe impl salsa::Update for GoFileIndex<'_> {
    unsafe fn maybe_update(old_pointer: *mut Self, new_value: Self) -> bool {
        let old = unsafe { &mut *old_pointer };
        if *old == new_value {
            false
        } else {
            *old = new_value;
            true
        }
    }
}

impl<'db> GoFileIndex<'db> {
    /// The import path of the package a workspace file belongs to.
    pub fn package_of(&self, db: &'db dyn Db, file_id: u32) -> Option<String> {
        self.by_id
            .get(&file_id)
            .map(|(pkg, _)| pkg.import_path(db).to_string())
    }

    /// The package a workspace file belongs to, and its mirrored handle.
    pub fn context_of(
        &self,
        file_id: u32,
    ) -> Option<(encore_gotypes::Package<'db>, encore_gotypes::GoFile<'db>)> {
        self.by_id.get(&file_id).copied()
    }
}

/// Builds the per-file semantic context for the workspace's Go mirror.
#[salsa::tracked(returns(ref))]
pub fn go_file_context<'db>(db: &'db dyn Db, ws: Workspace) -> GoFileIndex<'db> {
    let Some(gws) = ws.go(db) else {
        return GoFileIndex::default();
    };
    let mut by_id = BTreeMap::new();
    for &pkg in encore_gotypes::app_packages(db, gws) {
        if pkg.variant(db) != encore_gotypes::PkgVariant::Normal {
            continue;
        }
        for &gf in pkg.files(db) {
            if let encore_gotypes::FileOrigin::App(sf) = gf.origin(db) {
                by_id.insert(sf.file_id(db), (pkg, gf));
            }
        }
    }
    GoFileIndex { by_id }
}

/// The resource walk for one Go file, names resolved through the semantic
/// layer when the file belongs to a known package.
#[salsa::tracked(returns(ref))]
pub fn go_resolved_items(db: &dyn Db, ws: Workspace, file: SourceFile) -> StructuralResult {
    let Some(ParsedModule::Go(module)) = parse(db, file) else {
        return StructuralResult::default();
    };

    let context = go_file_context(db, ws)
        .by_id
        .get(&file.file_id(db))
        .copied();
    let Some((pkg, gf)) = context else {
        // Outside any known module: the syntactic fallback.
        let (summaries, diagnostics, named_binds) = crate::go::walk_module(&module);
        return StructuralResult {
            summaries,
            diagnostics,
            named_binds,
            usage_candidates: Vec::new(),
            service_refs: Vec::new(),
            env_reads: Vec::new(),
        };
    };
    let gws = ws.go(db).expect("the context exists, so the mirror does");

    // The alias table, clause-correct, minus aliases a package-scope name
    // shadows (a shadowed alias is not an import anywhere in this package).
    let scope = package_scope(db, pkg);
    let imports: HashMap<String, String> = file_imports(db, gws, gf)
        .by_name
        .iter()
        .filter(|(alias, _)| !scope.contains_key(&***alias))
        .map(|(alias, path)| (alias.to_string(), path.to_string()))
        .collect();

    // The occurrences that really are import references — what stops a
    // body-local shadow from matching — and the package-scope ones, which
    // bare cross-resource references (`Orders`) resolve through.
    let names = body_names(db, gws, pkg, gf);
    let import_occurrences: HashSet<u32> = names
        .iter()
        .filter(|o| o.kind == IdentKind::Import)
        .map(|o| o.range.start)
        .collect();
    let pkg_scope_occurrences: HashSet<u32> = names
        .iter()
        .filter(|o| o.kind == IdentKind::PkgScope)
        .map(|o| o.range.start)
        .collect();

    let index = crate::go::ids::SpanIndex::build(&module.file);
    let (service_refs, service_diagnostics) =
        crate::go::services::service_refs(&module.file, &index, &imports, &import_occurrences);
    let env_reads = crate::go::env::env_reads(&module.file, &index, &imports, &import_occurrences);
    let resolver = GoNameResolver::resolved(
        imports,
        import_occurrences,
        pkg.import_path(db).to_string(),
        pkg_scope_occurrences,
    );
    let (summaries, mut diagnostics, named_binds) = crate::go::walk_module_with(&module, &resolver);
    diagnostics.extend(service_diagnostics);
    StructuralResult {
        summaries,
        diagnostics,
        named_binds,
        usage_candidates: Vec::new(),
        service_refs,
        env_reads,
    }
}
