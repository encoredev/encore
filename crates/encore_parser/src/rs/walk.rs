//! File-level orchestration: select the resource extractors relevant to a file
//! (by its `encore::` imports) and run them, then assign stable disambiguators.
//! The Rust counterpart of [`crate::go::walk`].
//!
//! This runs eagerly inside [`super::parse_module`] (the `syn` tree isn't
//! `Send + Sync`, so it can't be deferred to a salsa query); its span-free output
//! is what [`super::walk_module`] later hands back from the stored bundle.

use std::collections::HashMap;

use crate::ir::{DiagDescriptor, NamedBind, ResourceKind, ResourceSummary};

use super::ids::SpanIndex;
use super::parseutil::UseTable;
use super::resources::{EXTRACTORS, Sink};

/// Discover all Encore infrastructure resources defined in `file`, and the
/// Binds it makes to resources declared elsewhere.
pub(super) fn extract(
    file: &syn::File,
    uses: &UseTable,
    index: &SpanIndex,
) -> (Vec<ResourceSummary>, Vec<NamedBind>, Vec<DiagDescriptor>) {
    let referenced = uses.referenced_modules();

    let mut sink = Sink::new(file, uses, index);
    for extractor in EXTRACTORS {
        // Run an extractor only if the file imports the `encore::<module>` its
        // resources live in (resources must be reached through a `use`).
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
/// duplicate or anonymous resources have distinct identities. Mirrors the Go
/// walk's identical step.
fn assign_disambiguators(resources: &mut [ResourceSummary]) {
    let mut counters: HashMap<(ResourceKind, String), u32> = HashMap::new();
    for r in resources.iter_mut() {
        let counter = counters.entry((r.kind, r.name.clone())).or_insert(0);
        r.disambiguator = *counter;
        *counter += 1;
    }
}
