//! Module-level orchestration: select the resource extractors relevant to a
//! module (by its imports) and run them, then assign stable disambiguators.

use std::collections::{HashMap, HashSet};

use oxc_ast::ast;
use oxc_semantic::Semantic;

use crate::ir::{DiagDescriptor, NamedBind, ResourceKind, ResourceSummary};

use super::SpanIndex;
use super::resources::{EXTRACTORS, Sink};

/// Discover all Encore infrastructure resources defined in `program`.
///
/// Runs eagerly inside [`super::parse_module`] on the arena-bound tree: the
/// `semantic` tables resolve identifiers (so imported names are distinguished
/// from shadowing locals) and supply the parent links the reference walk climbs;
/// `index` assigns the span-free `NodeId`s the summaries carry, so the salsa
/// layer can later join them against freshly-parsed positions.
pub(super) fn extract<'a>(
    program: &'a ast::Program<'a>,
    semantic: &Semantic<'a>,
    index: &SpanIndex,
) -> (Vec<ResourceSummary>, Vec<DiagDescriptor>, Vec<NamedBind>) {
    let imported = imported_packages(program);

    let mut sink = Sink::new(program, semantic, index);
    for extractor in EXTRACTORS {
        if extractor
            .interesting_pkgs
            .iter()
            .any(|pkg| imported.contains(*pkg))
        {
            (extractor.run)(&mut sink);
        }
    }

    let Sink {
        mut resources,
        diagnostics,
        named_binds,
        ..
    } = sink;
    assign_disambiguators(&mut resources);
    (resources, diagnostics, named_binds)
}

/// The set of module specifiers imported by the module.
fn imported_packages(program: &ast::Program) -> HashSet<String> {
    program
        .body
        .iter()
        .filter_map(|it| match it {
            ast::Statement::ImportDeclaration(import) => Some(import.source.value.to_string()),
            _ => None,
        })
        .collect()
}

/// Assign a stable per-`(kind, name)` disambiguator, in source order, so that
/// duplicate or anonymous resources have distinct identities. Mirrors
/// rust-analyzer's `AstIdMap` index disambiguator.
fn assign_disambiguators(resources: &mut [ResourceSummary]) {
    let mut counters: HashMap<(ResourceKind, String), u32> = HashMap::new();
    for r in resources.iter_mut() {
        let counter = counters.entry((r.kind, r.name.clone())).or_insert(0);
        r.disambiguator = *counter;
        *counter += 1;
    }
}
