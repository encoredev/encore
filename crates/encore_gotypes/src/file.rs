//! One Go file: reading it, parsing it, and the per-file firewall queries.
//!
//! [`GoFile`] unifies the two places source comes from — the app's own
//! [`SourceFile`] inputs (LOW durability, edited constantly)
//! and dependency/stdlib files read on demand through the
//! [`Toolchain`]'s loader (HIGH durability, immutable per
//! session) — so every downstream query has exactly one key type and inherits
//! the right durability from whatever it actually read.
//!
//! The three derived views of a parse each exist to give one kind of change
//! its own dependency edge:
//!
//! - [`structure`] compares ignoring positions and comments, so span- and comment-only
//!   edits *backdate* and the item lowering above it never sees them.
//! - [`file_header`] is the package clause, imports and build constraint —
//!   by value, so package membership backdates unless the header changed.
//! - Positions and docs/pragmas live in [`crate::items`]' own queries, fresh
//!   on every edit.
//!
//! # The stale-span footgun
//!
//! After backdating, [`structure`] holds the *previous* revision's tree with
//! stale spans. Nothing may read a position off it — positions come only from
//! [`crate::items::positions`], joined by [`crate::items::DefKey`].

use std::sync::Arc;

use encore_goparser::flat::{self, Spec};
use encore_goparser::parser::Mode;
use encore_goparser::token::FileSet;

use crate::input::{SourceFile, Toolchain};

/// A Go file the graph can read: an app input, or a dependency file read
/// through the toolchain's loader. Interned so `parse` has one key type.
#[salsa::interned(debug)]
pub struct GoFile<'db> {
    #[returns(ref)]
    pub origin: FileOrigin,
}

/// Where a [`GoFile`]'s bytes come from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FileOrigin {
    /// One of the app's own files — a mutable salsa input.
    App(SourceFile),
    /// A dependency or stdlib file, read on demand. Carries the toolchain so
    /// the read is keyed by — and depends on — the session state that made
    /// the path meaningful.
    Dep {
        toolchain: Toolchain,
        path: Arc<str>,
    },
}

/// The text of a file, wherever it comes from.
///
/// For an app file this is the input's text (LOW durability — re-read on
/// every edit). For a dependency file it is a *memoized impure read*: sound
/// because dependency source is immutable for the life of a `Toolchain`
/// (see the INVARIANT on [`Toolchain::loader`]), and HIGH durability, so an
/// app edit revalidates it in O(1) without touching disk.
#[salsa::tracked(returns(ref))]
pub fn file_text<'db>(db: &'db dyn salsa::Database, f: GoFile<'db>) -> Option<Arc<str>> {
    match f.origin(db) {
        FileOrigin::App(sf) => Some(sf.text(db).clone()),
        FileOrigin::Dep { toolchain, path } => {
            // Reading `epoch` is what makes the otherwise-invisible disk
            // dependency an explicit edge: bumping it re-reads.
            let _ = toolchain.epoch(db);
            toolchain.loader(db).0.read(path)
        }
    }
}

/// A parsed file: the typed tree, or the syntax errors that prevented one.
///
/// Equality is **exact** — positions and comments included — so any edit
/// propagates to the cheap positional queries. The span-ignoring firewall is
/// one level up, in [`structure`]. A tree is a function of its source, so
/// exact equality compares the sources.
#[derive(Debug, Clone)]
pub struct ParseResult {
    /// The tree, absent on a fatal parse error. It holds the file's text.
    pub file: Option<Arc<flat::Ast>>,
    /// Syntax errors, as file-local byte offsets. Returned as values — this
    /// crate never accumulates diagnostics (its queries run lazily, so an
    /// accumulator's contents would depend on what else happened to run).
    pub errors: Arc<[SyntaxError]>,
}

/// One syntax error, located by file-local byte offset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub offset: u32,
    pub message: String,
}

impl PartialEq for ParseResult {
    fn eq(&self, other: &Self) -> bool {
        self.errors == other.errors
            && match (&self.file, &other.file) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a.source() == b.source(),
                (None, None) => true,
                _ => false,
            }
    }
}

// SAFETY: Standard hand-written `Update` for a wrapper around a foreign type:
// overwrite `*old` and report whether it changed via `PartialEq`.
unsafe impl salsa::Update for ParseResult {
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

/// Parse a file. One fresh `FileSet` per file, so its base is 1 and every
/// position is `1 + byte offset` — file-local, never depending on any other
/// file. The parse deliberately does not read the file's *path*: feeding it
/// to the parser would put it in the tree, and a file move would re-parse.
#[salsa::tracked]
pub fn parse<'db>(db: &'db dyn salsa::Database, f: GoFile<'db>) -> ParseResult {
    let Some(text) = file_text(db, f) else {
        return ParseResult {
            file: None,
            errors: Arc::new([SyntaxError {
                offset: 0,
                message: "file could not be read".to_string(),
            }]),
        };
    };

    let fset = FileSet::new();
    let (ast, errors) = flat::parse_file(&fset, "", text.clone(), Mode::PARSE_COMMENTS);
    match errors.is_empty() {
        true => ParseResult {
            file: Some(Arc::new(ast)),
            errors: Arc::new([]),
        },
        false => ParseResult {
            file: None,
            errors: errors
                .iter()
                .map(|e| SyntaxError {
                    offset: e.position.offset.max(0) as u32,
                    message: e.message.clone(),
                })
                .collect(),
        },
    }
}

/// The tree viewed structurally: equality ignores positions *and comments*,
/// so a cosmetic edit backdates here and the item lowering never re-runs.
///
/// Unlike `encore_parser`'s Go frontend, directive comments are **not**
/// folded into this equality — `//x:y` pragma text gets its own dependency
/// edge through [`crate::items::pragma_index`], which both re-runs discovery
/// on a directive edit and spares the lowering a doc-comment edit.
#[derive(Debug, Clone)]
pub struct StructuralFile(pub Arc<flat::Ast>);

impl PartialEq for StructuralFile {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_pos(&other.0)
    }
}

// SAFETY: Standard hand-written `Update` for a wrapper around a foreign type:
// overwrite `*old` and report whether it changed via `PartialEq`.
unsafe impl salsa::Update for StructuralFile {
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

/// The firewall input to [`crate::items::item_tree`]: re-runs when [`parse`]
/// changes, but backdates whenever the edit was cosmetic.
///
/// INVARIANT / footgun: after backdating, this holds the **previous**
/// revision's tree with **stale spans**. Never read a range off it.
#[salsa::tracked]
pub fn structure<'db>(db: &'db dyn salsa::Database, f: GoFile<'db>) -> Option<StructuralFile> {
    parse(db, f).file.map(StructuralFile)
}

/// A file's header: what package membership needs, and nothing more.
///
/// By value, so an ordinary edit re-runs it and it backdates — package
/// membership never sees a body edit.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct FileHeader {
    /// The name in the package clause.
    pub package_name: Arc<str>,
    /// The file's imports, as written.
    pub imports: Vec<ImportSyntax>,
    /// The `//go:build` line's expression text, if the file has one.
    pub go_build: Option<Arc<str>>,
    /// Legacy `// +build` lines, consulted only when there is no `//go:build`.
    pub plus_build: Vec<Arc<str>>,
}

/// One import declaration, as written in the file.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct ImportSyntax {
    /// The explicit alias: `p` in `import p "path"`, `.` for a dot import,
    /// `_` for a blank import. `None` means the package's own name applies.
    pub alias: Option<Arc<str>>,
    /// The import path, unquoted.
    pub path: Arc<str>,
}

/// The package clause, imports, and build constraint of a file.
///
/// `None` when the file does not parse — a file with no package clause is in
/// no package.
#[salsa::tracked]
pub fn file_header<'db>(db: &'db dyn salsa::Database, f: GoFile<'db>) -> Option<FileHeader> {
    let result = parse(db, f);
    let ast = result.file.as_ref()?;
    let file = &ast.file;

    let imports = ast
        .list(file.imports)
        .iter()
        .filter_map(|&spec| match ast.spec(spec) {
            Spec::Import(spec) => Some(ImportSyntax {
                alias: spec.name.map(|id| Arc::from(ast.str(id.name))),
                path: Arc::from(unquote(ast.str(spec.path.value))),
            }),
            _ => None,
        })
        .collect();

    let (go_build, plus_build) = build_constraints(ast);
    Some(FileHeader {
        package_name: Arc::from(ast.str(file.name.name)),
        imports,
        go_build,
        plus_build,
    })
}

/// A file's `//go:build` line and legacy `// +build` lines. Build constraints
/// must appear before the package clause; comments after it cannot constrain
/// the build.
fn build_constraints(ast: &flat::Ast) -> (Option<Arc<str>>, Vec<Arc<str>>) {
    let file = &ast.file;
    let mut go_build = None;
    let mut plus_build = Vec::new();
    for &group in ast.list(file.comments) {
        for comment in ast.list(ast.comment_group(group).list) {
            if comment.slash >= file.package {
                continue;
            }
            let line = ast.str(comment.text);
            if encore_goparser::constraint::is_go_build(line) {
                go_build.get_or_insert_with(|| Arc::from(line));
            } else if encore_goparser::constraint::is_plus_build(line) {
                plus_build.push(Arc::from(line));
            }
        }
    }
    (go_build, plus_build)
}

/// What a file's membership in its package takes: the name in its package
/// clause, and its build constraints.
#[derive(Debug, Clone, PartialEq, Eq, salsa::Update)]
pub struct FileClause {
    pub package_name: Arc<str>,
    /// The `//go:build` line's expression text, if the file has one.
    pub go_build: Option<Arc<str>>,
    /// Legacy `// +build` lines, consulted only when there is no `//go:build`.
    pub plus_build: Vec<Arc<str>>,
}

/// A file's [`FileClause`], read without parsing past the package clause:
/// what choosing a dependency package's files takes, of every candidate
/// file, most of which nothing reads further. `None` when the clause does not
/// parse.
///
/// Of a dependency's file, only the head is read, the clause and the
/// constraints above it being at the top; the whole file when the head cuts
/// them off.
#[salsa::tracked]
pub fn file_clause<'db>(db: &'db dyn salsa::Database, f: GoFile<'db>) -> Option<FileClause> {
    /// What a file's head is read as: enough for a license, a build
    /// constraint and a doc comment before the package clause.
    const HEAD: usize = 8 * 1024;

    if let FileOrigin::Dep { toolchain, path } = f.origin(db) {
        let _ = toolchain.epoch(db);
        if let Some(head) = toolchain.loader(db).0.read_head(path, HEAD) {
            // A head shorter than asked for is the whole file. One as long
            // may have been cut short of the clause, or in it: its clause
            // counts only when the line it is on ends in the head.
            let whole = head.len() < HEAD - 4;
            match clause_of(head.clone()) {
                Some((clause, at)) if whole || head[at..].contains(['\n', ';']) => {
                    return Some(clause);
                }
                None if whole => return None,
                _ => {}
            }
        }
    }
    clause_of(file_text(db, f).clone()?).map(|(clause, _)| clause)
}

/// The [`FileClause`] of `text`, if its package clause parses, and the byte
/// offset of the clause's `package` keyword.
fn clause_of(text: Arc<str>) -> Option<(FileClause, usize)> {
    let fset = FileSet::new();
    let (ast, errors) = flat::parse_file(
        &fset,
        "",
        text,
        Mode::PACKAGE_CLAUSE_ONLY | Mode::PARSE_COMMENTS,
    );
    if !errors.is_empty() {
        return None;
    }
    let (go_build, plus_build) = build_constraints(&ast);
    // One fresh file set per parse: its base is 1.
    let at = (ast.file.package.0 - 1).max(0) as usize;
    let clause = FileClause {
        package_name: Arc::from(ast.str(ast.file.name.name)),
        go_build,
        plus_build,
    };
    Some((clause, at))
}

/// Strips one pair of quotes from a Go string literal — one pair, never
/// `trim_matches`, which would eat a literal's own trailing quote.
fn unquote(s: &str) -> &str {
    let s = s
        .strip_prefix('`')
        .or_else(|| s.strip_prefix('"'))
        .unwrap_or(s);
    s.strip_suffix('`')
        .or_else(|| s.strip_suffix('"'))
        .unwrap_or(s)
}
