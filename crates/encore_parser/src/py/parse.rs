//! Pure Python parsing on top of ruff (layer 1). This module knows nothing about
//! salsa; the salsa `parse` query simply calls [`parse_module`].
//!
//! Like the Go tree (and unlike syn/oxc), ruff's AST *is* `Send + Sync`, so it
//! could in principle be stored in salsa. We nonetheless follow the `rs` frontend's
//! eager-reduce shape — [`parse_module`] runs the whole language pipeline up front
//! and reduces it to [`ParsedPyModule`], a plain data bundle the later salsa queries
//! read from. The module body is retained so the structural firewall can compare it
//! with ruff's location-ignoring [`ComparableStmt`](ruff_python_ast::comparable).
//!
//! ruff positions come from each node's [`TextRange`](ruff_text_size::TextRange),
//! which is a byte range straight into the source, so it maps directly onto the
//! byte offsets a [`SourceRange`] needs.

use std::hash::{Hash, Hasher};

use ruff_python_ast::Stmt;

use crate::ir::{
    DiagDescriptor, Diagnostic, ErrorCode, NamedBind, PositionEntry, ResourceSummary, SourceRange,
    UsageCandidate,
};

use super::ids::{SpanIndex, compute_positions};
use super::parseutil::ImportTable;
use super::usage::PyImport;

/// A parsed Python file reduced to the facts the salsa layer needs.
#[derive(Debug)]
pub struct ParsedPyModule {
    pub file_id: u32,
    /// The span-free resources discovered by the walk (node ids, not ranges).
    pub(super) summaries: Vec<ResourceSummary>,
    /// The walk's span-free diagnostics (node ids, resolved to ranges later).
    pub(super) diagnostics: Vec<DiagDescriptor>,
    /// Fresh source ranges, indexed by [`NodeId`](crate::ir::NodeId).
    pub(super) positions: Vec<PositionEntry>,
    /// The `named` Binds the walk found.
    pub(super) named_binds: Vec<NamedBind>,
    /// Every reference to a name that may be a Bind (see [`super::usage`]).
    pub(super) usage_candidates: Vec<UsageCandidate>,
    /// The services the module names (see [`crate::ir::ServiceRef`]).
    pub(super) service_refs: Vec<crate::ir::ServiceRef>,
    /// The environment variables the module reads by name.
    pub(super) env_reads: Vec<crate::ir::EnvRead>,
    /// Every import statement, anywhere in the module.
    pub(super) imports: Vec<PyImport>,
    /// The module body, retained so [`super::eq_ignore_pos`] can compare it
    /// structurally (ignoring positions and trivia) via ruff's `ComparableStmt`.
    pub(super) body: Vec<Stmt>,
    /// A hash of the raw source text. `parse` must report a change on *any* edit
    /// (whitespace included) so [`super::positions`] refreshes its byte offsets; the
    /// structural comparison above deliberately ignores whitespace, so the text hash
    /// is what distinguishes a cosmetic edit at the `parse` level.
    text_hash: u64,
}

impl ParsedPyModule {
    /// Every import statement, anywhere in the module.
    pub fn imports(&self) -> &[PyImport] {
        &self.imports
    }

    /// The module's top-level statements.
    pub fn body(&self) -> &[Stmt] {
        &self.body
    }
}

impl PartialEq for ParsedPyModule {
    /// Exact equality: same file and same source text (via its hash). Any edit —
    /// including whitespace, which the structural comparison ignores — yields a
    /// different text hash, so `parse` reports a change and the cheap downstream
    /// `positions` refresh. The span-ignoring backdate lives one level up, in
    /// `StructuralModule`'s equality — see [`super::eq_ignore_pos`].
    fn eq(&self, other: &Self) -> bool {
        self.file_id == other.file_id && self.text_hash == other.text_hash
    }
}

fn hash_text(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// Parse a single Python source file and reduce it to a [`ParsedPyModule`]. A parse
/// error yields `None` for the module plus a [`ErrorCode::SyntaxError`] diagnostic
/// per reported error.
pub fn parse_module(
    file_id: u32,
    _path: &str,
    text: &str,
) -> (Option<ParsedPyModule>, Vec<Diagnostic>) {
    let parsed = match ruff_python_parser::parse_module(text) {
        Ok(parsed) => parsed,
        Err(err) => {
            return (None, vec![syntax_diagnostic(file_id, &err)]);
        }
    };

    // ruff recovers from many syntax errors and still produces a (partial) tree;
    // treat any reported error as fatal — like the Rust frontend — so we never
    // extract resources from a malformed module.
    if !parsed.errors().is_empty() {
        let diagnostics = parsed
            .errors()
            .iter()
            .map(|e| syntax_diagnostic(file_id, e))
            .collect();
        return (None, diagnostics);
    }

    // ruff stores node bodies in a `ThinVec`; collect into a `Vec` so the bundle
    // doesn't need to name (or depend on) the `thin-vec` crate.
    let body: Vec<Stmt> = parsed.into_syntax().body.into_iter().collect();

    let positions = compute_positions(&body, file_id);
    let index = SpanIndex::new(&positions);
    let imports = ImportTable::build(&body);
    let (summaries, named_binds, mut diagnostics) = super::walk::extract(&body, &imports, &index);
    let module_imports = super::usage::imports(&body);
    let candidates = super::usage::candidates(&body, &imports, &module_imports, &index);
    drop(index);
    diagnostics.extend(candidates.diagnostics);

    let module = ParsedPyModule {
        file_id,
        summaries,
        diagnostics,
        positions,
        named_binds,
        usage_candidates: candidates.usage,
        service_refs: candidates.service_refs,
        env_reads: candidates.env_reads,
        imports: module_imports,
        body,
        text_hash: hash_text(text),
    };
    (Some(module), Vec::new())
}

/// Build a [`ErrorCode::SyntaxError`] diagnostic from a ruff [`ParseError`].
fn syntax_diagnostic(file_id: u32, err: &ruff_python_parser::ParseError) -> Diagnostic {
    let range = err.location;
    Diagnostic::error(
        ErrorCode::SyntaxError,
        err.to_string(),
        Some(SourceRange::new(
            file_id,
            range.start().to_u32(),
            range.end().to_u32(),
        )),
    )
}
