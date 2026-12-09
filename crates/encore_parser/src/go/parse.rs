//! Pure Go parsing on top of `encore_goparser` (layer 1). This module knows
//! nothing about salsa; the salsa `parse` query simply calls [`parse_module`].
//!
//! `encore_goparser` produces a flat, index-based syntax tree
//! ([`encore_goparser::flat`]), which keeps the file's text.
//! [`ParsedGoModule`] wraps that tree (behind an `Arc` at the salsa layer) plus
//! the file id used to build [`SourceRange`]s. The whole module is `Send + Sync`,
//! so it can be returned from a salsa tracked query.
//!
//! Go positions are `base + byte_offset` (`base` being the file's start, recorded
//! as `file_start`); [`ParsedGoModule::offset`] recovers the 0-based byte offset a
//! [`SourceRange`] needs.

use std::sync::Arc;

use encore_goparser::flat::Ast;
use encore_goparser::parser::Mode;
use encore_goparser::token::FileSet;
use encore_goparser::token::Pos;

use crate::ir::{Diagnostic, ErrorCode, SourceRange};

/// A parsed Go file: the typed AST plus the file id used to build
/// [`SourceRange`]s.
#[derive(Debug)]
pub struct ParsedGoModule {
    /// The file's tree, shared with the Go semantic layer's parse of the same
    /// file (see [`parse_mirrored`]).
    pub file: Arc<Ast>,
    pub file_id: u32,
}

impl ParsedGoModule {
    /// The 0-based byte offset of a token position within the file. Positions
    /// are `base + offset`, so subtract the file's `base` (its `file_start`);
    /// an invalid (`NO_POS`) position maps to 0.
    pub(super) fn offset(&self, pos: Pos) -> u32 {
        (pos.0 - self.file.file.file_start.0).max(0) as u32
    }

    /// The source range spanning `lo..hi`.
    pub(super) fn range(&self, lo: Pos, hi: Pos) -> SourceRange {
        SourceRange::new(self.file_id, self.offset(lo), self.offset(hi))
    }
}

impl PartialEq for ParsedGoModule {
    /// Exact structural equality, *including* positions and comments. Any edit
    /// that shifts an offset or touches a comment yields a different tree, so
    /// `parse` reports a change and the cheap downstream `positions` refresh.
    ///
    /// The span-ignoring backdate (which keeps the resolver off the cosmetic-edit
    /// path) happens one level up, in `StructuralGoModule`'s equality — see
    /// [`super::eq_ignore_pos`].
    fn eq(&self, other: &Self) -> bool {
        // A tree is a function of its source.
        self.file_id == other.file_id
            && (Arc::ptr_eq(&self.file, &other.file) || self.file.source() == other.file.source())
    }
}

/// Parse a single Go source file. Comments are requested (so doc comments are
/// available to the positional pass) and object resolution is skipped (we do our
/// own import-based name matching). A fatal parse error yields `None` for the
/// module plus a [`ErrorCode::SyntaxError`] diagnostic per reported error.
pub fn parse_module(
    file_id: u32,
    path: &str,
    text: &str,
) -> (Option<ParsedGoModule>, Vec<Diagnostic>) {
    let fset = FileSet::new();
    let (ast, errors) = encore_goparser::flat::parse_file(
        &fset,
        path,
        Arc::<str>::from(text),
        Mode::PARSE_COMMENTS,
    );
    match errors.is_empty() {
        true => (
            Some(ParsedGoModule {
                file: Arc::new(ast),
                file_id,
            }),
            Vec::new(),
        ),
        false => {
            let diagnostics = errors
                .iter()
                .map(|e| {
                    let lo = e.position.offset.max(0) as u32;
                    Diagnostic::error(
                        ErrorCode::SyntaxError,
                        e.message.clone(),
                        Some(SourceRange::new(file_id, lo, lo)),
                    )
                })
                .collect();
            (None, diagnostics)
        }
    }
}

/// [`parse_module`] for a file the Go semantic layer mirrors: its parse of the
/// mirror, which is the same tree (it parses the same text the same way, just
/// without the path, which only error positions would show), so a Go file is
/// parsed once rather than once per layer.
pub fn parse_mirrored(
    db: &dyn salsa::Database,
    file_id: u32,
    mirror: encore_gotypes::SourceFile,
) -> (Option<ParsedGoModule>, Vec<Diagnostic>) {
    let go_file = encore_gotypes::GoFile::new(db, encore_gotypes::FileOrigin::App(mirror));
    let parsed = encore_gotypes::parse(db, go_file);
    match parsed.file {
        Some(file) => (Some(ParsedGoModule { file, file_id }), Vec::new()),
        None => {
            let diagnostics = parsed
                .errors
                .iter()
                .map(|e| {
                    Diagnostic::error(
                        ErrorCode::SyntaxError,
                        e.message.clone(),
                        Some(SourceRange::new(file_id, e.offset, e.offset)),
                    )
                })
                .collect();
            (None, diagnostics)
        }
    }
}
