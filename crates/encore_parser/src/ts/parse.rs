//! Pure TypeScript parsing on top of oxc (layer 1). This module knows nothing
//! about salsa; the salsa `parse` query simply calls [`parse_module`].
//!
//! The oxc AST is arena-allocated (it borrows from an `oxc_allocator::Allocator`),
//! so — like the `syn` tree in [`crate::rs`], and unlike the Go tree — it can't be
//! stored in salsa and flowed through the `parse → structure → resolved_items →
//! positions` pipeline. Instead [`parse_module`] runs that whole pipeline eagerly
//! on the local tree and reduces it to [`ParsedTsModule`], a plain `Send + Sync`
//! data bundle: the discovered resource summaries, their fresh positions (with doc
//! comments), and a hash of the source text. The later salsa queries just read
//! from this bundle.
//!
//! Identifier resolution needs no ambient state here (unlike swc's `Globals`):
//! `oxc_semantic` builds its symbol/reference tables as a pure function of the
//! AST, so identical input always yields an equal result.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};

use oxc_allocator::Allocator;
use oxc_ast::{AstKind, ast};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::{GetSpan, SourceType};

use crate::ir::{
    DiagDescriptor, Diagnostic, ErrorCode, NamedBind, PositionEntry, ResourceKind, ResourceSummary,
    ServiceRef, SourceRange, UsageCandidate,
};

use encore_tstypes::docs::DocComments;

use super::ids::{SpanIndex, compute_positions};

/// A parsed TypeScript module reduced to the `Send + Sync` facts the salsa layer
/// needs. Holds no oxc nodes (which borrow the arena); the oxc tree is consumed
/// and dropped inside [`parse_module`].
#[derive(Debug)]
pub struct ParsedTsModule {
    pub file_id: u32,
    /// The span-free resources discovered by the walk (node ids, not ranges).
    pub(super) summaries: Vec<ResourceSummary>,
    /// The walk's span-free diagnostics (node ids, resolved to ranges later).
    pub(super) diagnostics: Vec<DiagDescriptor>,
    /// The `named` Binds the walk found.
    pub(super) named_binds: Vec<NamedBind>,
    /// Config and Request Context type arguments by constructor start offset.
    /// A module can declare the same `var` name more than once.
    pub(super) schema_types: HashMap<u32, SchemaType>,
    /// Every reference to a name that may be a Bind (see [`super::usage`]).
    pub(super) usage_candidates: Vec<UsageCandidate>,
    /// The services the module names (see [`crate::ir::ServiceRef`]).
    pub(super) service_refs: Vec<ServiceRef>,
    /// The environment variables the module reads by name.
    pub(super) env_reads: Vec<crate::ir::EnvRead>,
    /// Fresh source ranges + docs, indexed by [`NodeId`](crate::ir::NodeId).
    pub(super) positions: Vec<PositionEntry>,
    /// A hash of the raw source text. `parse` must report a change on *any* edit
    /// (whitespace and comments included) so [`super::positions`] refreshes its
    /// byte offsets and docs; the span-free summaries deliberately ignore those,
    /// so the text hash is what distinguishes a cosmetic edit at the `parse`
    /// level. The span-ignoring backdate lives one level up — see
    /// [`super::eq_ignore_pos`].
    text_hash: u64,
}

impl PartialEq for ParsedTsModule {
    /// Exact equality: same file and same source text (via its hash), mirroring
    /// [`crate::rs::ParsedRsModule`].
    fn eq(&self, other: &Self) -> bool {
        self.file_id == other.file_id && self.text_hash == other.text_hash
    }
}

fn hash_text(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Parse a single TypeScript source file and reduce it to a [`ParsedTsModule`].
///
/// Returns `None` for the module only on a fatal parse error; non-fatal parse
/// errors are returned as diagnostics alongside a best-effort module (whose
/// walk runs on the recovered AST), matching the old swc behavior.
pub fn parse_module(
    file_id: u32,
    text: &str,
    path: &str,
) -> (Option<ParsedTsModule>, Vec<Diagnostic>) {
    let source_type = source_type(path);
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, text, source_type).parse();

    // JavaScript is parsed for what it declares and uses, but is often not the
    // app's own (a vendored script, a bundler's config): Encore leaves its
    // syntax to its runtime.
    let mut diagnostics: Vec<Diagnostic> = match source_type.is_javascript() {
        true => Vec::new(),
        false => ret
            .diagnostics
            .iter()
            .map(|e| {
                // An oxc diagnostic's location is its first label (if any).
                let range = e.labels.as_slice().first().map(|l| {
                    let lo = l.offset();
                    SourceRange::new(file_id, lo, lo + l.len())
                });
                Diagnostic::error(ErrorCode::SyntaxError, e.message.to_string(), range)
            })
            .collect(),
    };
    diagnostics.extend(sdk_requires(file_id, text));
    if ret.panicked {
        return (None, diagnostics);
    }
    let program = ret.program;

    // Run the whole language pipeline here, on the local (arena-bound) tree, and
    // keep only the plain-data results. Semantic analysis resolves identifiers so
    // the walk distinguishes imported names from shadowing locals; `build_nodes`
    // gives the parent links the reference walk climbs.
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&program)
        .semantic;
    let docs = DocComments::build(text, &program);
    let positions = compute_positions(&program, &docs, file_id);
    let index = SpanIndex::new(&positions);
    let (summaries, mut walk_diagnostics, named_binds) =
        super::walk::extract(&program, &semantic, &index);
    let schema_types = schema_types(file_id, &semantic, &index, &docs, &summaries, &named_binds);
    let usage_candidates = super::usage::candidates(&program, &semantic, &index);
    let service_refs = super::usage::service_refs(&program, &semantic, &index);
    walk_diagnostics.extend(service_refs.diagnostics);
    let env_reads = super::env::env_reads(&program, &semantic, &index);
    drop(index);

    let module = ParsedTsModule {
        file_id,
        summaries,
        diagnostics: walk_diagnostics,
        named_binds,
        schema_types,
        usage_candidates,
        service_refs: service_refs.refs,
        env_reads,
        positions,
        text_hash: hash_text(text),
    };
    (Some(module), diagnostics)
}

#[derive(Debug)]
pub(super) struct SchemaType {
    pub expr: encore_tstypes::items::TypeExpr,
    pub range: SourceRange,
}

/// Keep just the type arguments needed for schema lowering before dropping
/// the arena. Resolving them against the module graph stays in the queries.
fn schema_types(
    file_id: u32,
    semantic: &Semantic<'_>,
    index: &SpanIndex,
    docs: &DocComments,
    summaries: &[ResourceSummary],
    named_binds: &[NamedBind],
) -> HashMap<u32, SchemaType> {
    let declarations = summaries
        .iter()
        .filter(|r| matches!(r.kind, ResourceKind::Config | ResourceKind::ContextField))
        .filter_map(|r| Some((r.bind_name.as_deref()?, r.node_id)));
    let named_fields = named_binds
        .iter()
        .filter(|b| b.resource.kind == ResourceKind::ContextField)
        .map(|b| (b.bind_name.as_str(), b.node_id));

    let scopes = semantic.scoping();
    let mut types = HashMap::new();
    for (name, id) in declarations.chain(named_fields) {
        let Some(symbol) = scopes.get_root_binding(name.into()) else {
            continue;
        };
        // A type and a value can share a symbol. Only the variable holds
        // the initializer we discovered in the resource walk.
        for node in scopes.symbol_declarations(symbol) {
            let AstKind::VariableDeclarator(decl) = semantic.nodes().kind(node) else {
                continue;
            };
            let Some(init) = &decl.init else {
                continue;
            };
            if index.lookup(init.span()) != Some(id) {
                continue;
            }
            let args = match init {
                ast::Expression::CallExpression(call) => call.type_arguments.as_ref(),
                ast::Expression::NewExpression(new) => new.type_arguments.as_ref(),
                _ => None,
            };
            if let Some(arg) = args.and_then(|args| args.params.first()) {
                let span = arg.span();
                types.insert(
                    init.span().start,
                    SchemaType {
                        expr: encore_tstypes::lower_type(arg, docs),
                        range: SourceRange::new(file_id, span.start, span.end),
                    },
                );
            }
            break;
        }
    }
    types
}

/// How to parse the file at `path`: as TypeScript, TSX or a declaration
/// file, or as JavaScript or JSX, each as an ES module, as swc's
/// `parse_module` did, rather than letting the parser infer module-vs-script
/// from import/export presence. `.cjs` and `.cts` are CommonJS.
pub(super) fn source_type(path: &str) -> SourceType {
    let declaration = [".d.ts", ".d.mts", ".d.cts"]
        .iter()
        .any(|ext| path.ends_with(ext));
    if declaration {
        return SourceType::d_ts();
    }
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    match path.ends_with(".cjs") || path.ends_with(".cts") {
        true => source_type,
        false => source_type.with_module(true),
    }
}

/// A warning for each `require()` of the Encore SDK in `text`: only ES
/// module imports are seen, so the resources a file declares or uses
/// through `require()` get no access to them.
fn sdk_requires(file_id: u32, text: &str) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    for quote in ['"', '\'', '`'] {
        let needle = format!("require({quote}@encore.dev/sdk");
        for (at, _) in text.match_indices(&needle) {
            out.push(Diagnostic::warning(
                ErrorCode::CommonJsRequire,
                "the Encore SDK is loaded with `require()`: Encore only analyzes ES module \
                 imports, so resources declared or used through `require()` won't be granted \
                 access; use an ES module `import` instead",
                Some(SourceRange::new(
                    file_id,
                    at as u32,
                    (at + needle.len()) as u32,
                )),
            ));
        }
    }
    out
}
