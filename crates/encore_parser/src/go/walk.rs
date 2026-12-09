//! File-level orchestration: select the resource extractors relevant to a file
//! (by its imports) and run them, then assign stable disambiguators. The Go
//! counterpart of [`crate::ts::walk`].
//!
//! Unlike the TypeScript walk there is no resolver pass: Go references are
//! matched structurally by `(import path, function)`, so discovery reads the
//! parsed tree directly.

use std::collections::{HashMap, HashSet};

use crate::ir::{DiagDescriptor, NamedBind, ResourceKind, ResourceSummary};

use super::ids::SpanIndex;
use super::parse::ParsedGoModule;
use super::parseutil::GoNameResolver;
use super::resources::{EXTRACTORS, Sink};

/// Discover all Encore infrastructure resources defined in `module`, with the
/// syntactic name resolver — the fallback for a file outside any known module.
/// The package-aware path builds a resolved [`GoNameResolver`] and calls
/// [`walk_module_with`].
pub fn walk_module(
    module: &ParsedGoModule,
) -> (Vec<ResourceSummary>, Vec<DiagDescriptor>, Vec<NamedBind>) {
    let resolver = GoNameResolver::syntactic(&module.file);
    walk_module_with(module, &resolver)
}

/// Discover all Encore infrastructure resources defined in `module`, resolving
/// names through `resolver`.
pub fn walk_module_with(
    module: &ParsedGoModule,
    resolver: &GoNameResolver,
) -> (Vec<ResourceSummary>, Vec<DiagDescriptor>, Vec<NamedBind>) {
    let imported_paths: HashSet<&str> = resolver.import_paths().collect();

    // Build ids over the same tree `positions` resolves, so the walk emits
    // span-free node ids the salsa layer can later join against fresh positions.
    let index = SpanIndex::build(&module.file);
    let mut sink = Sink::new(&module.file, resolver, &index);
    for extractor in EXTRACTORS {
        // An empty `interesting_pkgs` means "always run" — for resources detected
        // by shape rather than an import.
        let relevant = extractor.interesting_pkgs.is_empty()
            || extractor
                .interesting_pkgs
                .iter()
                .any(|pkg| imported_paths.contains(*pkg));
        if relevant {
            (extractor.run)(&mut sink);
        }
    }

    // A tracked constructor referenced without being called declares nothing,
    // and the failure is silent — the app then uses infrastructure Encore
    // never provisions. One rule for every kind.
    check_constructor_references(&mut sink);

    let Sink {
        mut resources,
        diagnostics,
        named_binds,
        ..
    } = sink;
    assign_disambiguators(&mut resources);
    (resources, diagnostics, named_binds)
}

/// Reports every reference to a tracked constructor that is not a call.
fn check_constructor_references(sink: &mut Sink) {
    use crate::ir::ErrorCode;
    use encore_goparser::flat::visit::{
        AstNodePath, NodeRef, Visit, VisitControl, inspect_with_path,
    };
    use encore_goparser::flat::{Ast, Expr, ExprId};

    struct Check<'a> {
        ast: &'a Ast,
        resolver: &'a GoNameResolver,
        found: Vec<(String, String, ExprId)>,
    }
    impl<'a> Visit<'a> for Check<'a> {
        fn visit(&mut self, node: NodeRef<'a>, path: &AstNodePath<'a>) -> VisitControl {
            let NodeRef::SelectorExpr(sel_id, sel) = node else {
                return VisitControl::Continue;
            };
            let ast = self.ast;
            let Expr::Ident(qualifier) = ast.expr(sel.x) else {
                return VisitControl::Continue;
            };
            let Some(import_path) = self.resolver.import_path_at(ast, *qualifier) else {
                return VisitControl::Continue;
            };
            let func = ast.str(sel.sel.name);
            let tracked = super::resources::TRACKED_CONSTRUCTORS
                .iter()
                .any(|(path, funcs)| *path == import_path && funcs.contains(&func));
            if !tracked {
                return VisitControl::Continue;
            }
            // In call position — directly, or through the index expression
            // generics introduce — the reference is the constructor doing its
            // job. Anything else takes its value.
            let mut it = path.iter().rev();
            let called = match it.next().map(|f| f.node) {
                Some(NodeRef::CallExpr(..)) => true,
                Some(NodeRef::IndexExpr(..)) | Some(NodeRef::IndexListExpr(..)) => {
                    matches!(it.next().map(|f| f.node), Some(NodeRef::CallExpr(..)))
                }
                _ => false,
            };
            if !called {
                self.found
                    .push((import_path.to_string(), func.to_string(), sel_id));
            }
            VisitControl::Continue
        }
    }

    let mut check = Check {
        ast: sink.file,
        resolver: sink.resolver,
        found: Vec::new(),
    };
    inspect_with_path(sink.file, &mut check);
    for (path, func, sel) in check.found {
        sink.err(
            ErrorCode::InvalidResourceBinding,
            format!(
                "{}.{func} must be called; a reference to the constructor declares nothing",
                path.rsplit('/').next().unwrap_or(&path),
            ),
            &sel,
        );
    }
}

/// Assign a stable per-`(kind, name)` disambiguator, in source order, so that
/// duplicate or anonymous resources have distinct identities. Mirrors the TS
/// walk's identical step.
fn assign_disambiguators(resources: &mut [ResourceSummary]) {
    let mut counters: HashMap<(ResourceKind, String), u32> = HashMap::new();
    for r in resources.iter_mut() {
        let counter = counters.entry((r.kind, r.name.clone())).or_insert(0);
        r.disambiguator = *counter;
        *counter += 1;
    }
}
