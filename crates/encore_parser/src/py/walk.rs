//! File-level orchestration: select the resource extractors relevant to a file (by
//! its resolved `encore.*` calls) and run them, then assign stable disambiguators. The
//! Python counterpart of [`crate::rs::walk`].

use std::collections::HashMap;

use ruff_python_ast::Stmt;

use crate::ir::{DiagDescriptor, NamedBind, ResourceKind, ResourceSummary};

use super::ids::SpanIndex;
use super::parseutil::ImportTable;
use super::resources::{EXTRACTORS, Sink};

/// Discover all Encore infrastructure resources defined in `body`, and the
/// Binds it makes to resources declared elsewhere.
pub(super) fn extract(
    body: &[Stmt],
    imports: &ImportTable,
    index: &SpanIndex,
) -> (Vec<ResourceSummary>, Vec<NamedBind>, Vec<DiagDescriptor>) {
    let referenced = imports.referenced_modules(body);

    let mut sink = Sink::new(body, imports, index);
    for extractor in EXTRACTORS {
        // Run an extractor only if a call resolves to its resource module.
        let relevant = extractor
            .interesting_pkgs
            .iter()
            .any(|pkg| referenced.contains(*pkg));
        if relevant {
            (extractor.run)(&mut sink);
        }
    }

    let Sink {
        mut resources,
        named_binds,
        diagnostics,
        ..
    } = sink;
    assign_disambiguators(&mut resources);
    (resources, named_binds, diagnostics)
}

/// Assign a stable per-`(kind, name)` disambiguator, in source order, so that
/// duplicate or anonymous resources have distinct identities. Mirrors the Go/Rust
/// walk's identical step.
fn assign_disambiguators(resources: &mut [ResourceSummary]) {
    let mut counters: HashMap<(ResourceKind, String), u32> = HashMap::new();
    for r in resources.iter_mut() {
        let counter = counters.entry((r.kind, r.name.clone())).or_insert(0);
        r.disambiguator = *counter;
        *counter += 1;
    }
}
